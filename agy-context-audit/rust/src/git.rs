//! Git repository discovery with verified linked-worktree normalization.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::config::Config;
use crate::fs_safe::{ensure_not_symlink, read_regular_no_follow};
use crate::sanitize_inline;

/// Canonical repository identity resolved from a working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProject {
    /// Stable normalized identifier (workspace-relative forward-slash path, or directory basename).
    pub id: String,
    /// Canonical path to the main repository checkout (verified linked worktrees normalize here).
    pub main_root: PathBuf,
    /// Matched workspace root from [`Config::workspace_roots`], if any.
    pub matched_root: Option<PathBuf>,
    /// Whether the inspected `cwd` lives inside a verified linked Git worktree.
    pub is_worktree: bool,
    /// Whether the project is included by `workspace_roots` and not excluded by `ignore_dirs`.
    pub tracked: bool,
}

/// Resolves the canonical Git project for `cwd`, normalizing verified linked worktrees to the main
/// repository root via `git rev-parse --git-common-dir` (ignoring inherited `GIT_DIR` /
/// `GIT_WORK_TREE` / `GIT_COMMON_DIR` env overrides).
///
/// Returns `None` when `cwd` is not inside a non-bare Git working tree or when `git` is
/// unavailable.
#[must_use]
pub fn resolve_project(cwd: &Path, cfg: &Config) -> Option<ResolvedProject> {
    if !cwd.is_dir() {
        return None;
    }

    let is_bare = git_stdout(cwd, &["rev-parse", "--is-bare-repository"])?;
    if is_bare == "true" {
        return None;
    }

    let toplevel_raw = git_stdout(cwd, &["rev-parse", "--show-toplevel"])?;
    if toplevel_raw.is_empty() {
        return None;
    }
    let toplevel = canonicalize_from(cwd, &toplevel_raw);

    let git_dir_raw = git_stdout(cwd, &["rev-parse", "--git-dir"])?;
    let git_dir = canonicalize_from(cwd, &git_dir_raw);

    let common_raw = git_stdout(cwd, &["rev-parse", "--git-common-dir"])?;
    let common_dir = canonicalize_from(cwd, &common_raw);

    let (main_root, is_worktree) =
        if common_dir.file_name().and_then(|n| n.to_str()) == Some(".git") {
            let candidate = common_dir
                .parent()
                .map(|p| p.canonicalize().unwrap_or_else(|_| p.to_path_buf()))
                .unwrap_or_else(|| toplevel.clone());
            if candidate == toplevel {
                (toplevel, false)
            } else if verify_worktree_backpointer(&toplevel, &git_dir, &common_dir) {
                (candidate, true)
            } else {
                // Forged `.git` `gitdir:` file without matching back-pointer under `<common>/worktrees/`.
                (toplevel, false)
            }
        } else {
            // Submodule (`.git/modules/<name>`) or non-standard layout: keep toplevel.
            (toplevel, false)
        };

    let has_roots = !cfg.expanded_workspace_roots().is_empty();

    let (matched_root, raw_id, tracked) =
        if let Some((root, rel)) = cfg.match_workspace_root(&main_root) {
            let ignored = cfg.is_ignored_relative(&rel);
            let id = path_to_forward_slash(&rel);
            (Some(root), id, !ignored)
        } else if has_roots {
            let id = basename_id(&main_root)?;
            (None, id, false)
        } else {
            let id = basename_id(&main_root)?;
            let ignored = cfg.is_ignored_relative(Path::new(&id));
            (None, id, !ignored)
        };

    let id = sanitize_inline(&raw_id);
    if id.is_empty() {
        return None;
    }

    Some(ResolvedProject {
        id,
        main_root,
        matched_root,
        is_worktree,
        tracked,
    })
}

/// Verifies that `git_dir` sits directly beneath `<common_dir>/worktrees/<name>` and its `gitdir`
/// file points back to `<toplevel>/.git`.
fn verify_worktree_backpointer(toplevel: &Path, git_dir: &Path, common_dir: &Path) -> bool {
    let worktrees_dir = common_dir.join("worktrees");
    if git_dir.parent() != Some(worktrees_dir.as_path()) {
        return false;
    }
    let expected = toplevel.join(".git");
    if ensure_not_symlink(&expected).is_err() {
        return false;
    }
    let back_file = git_dir.join("gitdir");
    let Ok(Some(raw)) = read_regular_no_follow(&back_file) else {
        return false;
    };
    let target_str = raw.trim_end_matches(['\r', '\n']);
    if target_str.is_empty() {
        return false;
    }
    let back_target = canonicalize_from(git_dir, target_str);
    let expected_canon = expected.canonicalize().unwrap_or(expected);
    back_target == expected_canon
}

fn git_stdout(cwd: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?;
    Some(s.trim_end_matches(['\r', '\n']).to_string())
}

fn canonicalize_from(base: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    };
    abs.canonicalize().unwrap_or(abs)
}

fn basename_id(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_string_lossy().into_owned();
    let cleaned = sanitize_inline(&name);
    (!cleaned.is_empty()).then_some(cleaned)
}

fn path_to_forward_slash(rel: &Path) -> String {
    rel.iter()
        .map(|part| part.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}
