//! Zero-subprocess Git topology inspection (main repository vs linked worktree vs submodule).

use std::fs;
use std::path::{Path, PathBuf};

use crate::path_util::{resolve_path_buf_safe, resolve_path_safe, safe_expanduser};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRepoInfo {
    pub root: PathBuf,
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
    pub main_root: PathBuf,
    pub is_linked: bool,
    pub wt_name: String,
    pub branch: String,
}

/// Read active branch name or 7-char detached SHA from `<git_dir>/HEAD`.
pub fn read_git_head(git_dir: &Path) -> String {
    let Ok(head) = fs::read_to_string(git_dir.join("HEAD")) else {
        return String::new();
    };
    let Some(first_line) = head.lines().next() else {
        return String::new();
    };
    let first = first_line.trim();
    if let Some(rest) = first.strip_prefix("ref:") {
        let r = rest.trim();
        return r.strip_prefix("refs/heads/").unwrap_or(r).to_string();
    }
    first.chars().take(7).collect()
}

fn path_components_str(p: &Path) -> Vec<String> {
    p.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect()
}

/// Inspect an explicit `GIT_DIR` path (e.g., from `--git-dir` or `GIT_DIR` env).
pub fn inspect_git_dir_directly(git_dir: &Path) -> Option<GitRepoInfo> {
    let resolved_gd = resolve_path_buf_safe(git_dir, None).ok()?;
    if !resolved_gd.is_dir() {
        return None;
    }

    let parts = path_components_str(&resolved_gd);
    let mut common_dir = resolved_gd.clone();
    if let Ok(cd_raw) = fs::read_to_string(resolved_gd.join("commondir")) {
        let trimmed = cd_raw.trim();
        if !trimmed.is_empty() && !trimmed.contains('\0') {
            let cd_path = safe_expanduser(trimmed);
            let joined = if cd_path.is_absolute() {
                cd_path
            } else {
                resolved_gd.join(cd_path)
            };
            if let Ok(res) = resolve_path_buf_safe(&joined, None) {
                common_dir = res;
            }
        }
    } else if parts.len() >= 3
        && parts[parts.len() - 2] == "worktrees"
        && parts[parts.len() - 3] == ".git"
        && let Some(p1) = resolved_gd.parent()
        && let Some(p2) = p1.parent()
        && let Ok(res) = resolve_path_buf_safe(p2, None)
    {
        common_dir = res;
    }

    let is_linked = parts.len() >= 2 && parts[parts.len() - 2] == "worktrees";
    if is_linked {
        let main_root_raw = if common_dir.file_name().is_some_and(|n| n == ".git") {
            common_dir.parent().unwrap_or(&common_dir).to_path_buf()
        } else {
            common_dir.clone()
        };
        let mut wt_root = resolved_gd.clone();
        if let Ok(gd_ref) = fs::read_to_string(resolved_gd.join("gitdir")) {
            let trimmed = gd_ref.trim();
            if !trimmed.is_empty()
                && !trimmed.contains('\0')
                && let Ok(wt_dot_git) = resolve_path_safe(trimmed, Some(&resolved_gd))
            {
                wt_root = if wt_dot_git.file_name().is_some_and(|n| n == ".git") {
                    wt_dot_git.parent().unwrap_or(&wt_dot_git).to_path_buf()
                } else {
                    wt_dot_git
                };
            }
        }
        let main_root = resolve_path_buf_safe(&main_root_raw, None).unwrap_or(main_root_raw);
        let wt_name = parts.last().cloned().unwrap_or_default();
        let branch = read_git_head(&resolved_gd);
        return Some(GitRepoInfo {
            root: wt_root,
            git_dir: resolved_gd,
            common_dir,
            main_root,
            is_linked: true,
            wt_name,
            branch,
        });
    }

    let main_root_raw = if resolved_gd.file_name().is_some_and(|n| n == ".git") {
        resolved_gd.parent().unwrap_or(&resolved_gd).to_path_buf()
    } else {
        resolved_gd.clone()
    };
    let main_root = resolve_path_buf_safe(&main_root_raw, None).unwrap_or(main_root_raw);
    let branch = read_git_head(&resolved_gd);
    Some(GitRepoInfo {
        root: main_root.clone(),
        git_dir: resolved_gd,
        common_dir,
        main_root,
        is_linked: false,
        wt_name: String::new(),
        branch,
    })
}

/// Inspect Git topology (main repo vs linked worktree) without spawning `git`.
pub fn find_git_repo_info(path: &Path) -> Option<GitRepoInfo> {
    if path.as_os_str().is_empty() {
        return None;
    }
    let start = resolve_path_buf_safe(path, None).ok()?;
    let start_is_existing_dir = fs::metadata(&start).is_ok_and(|m| m.is_dir());

    let candidates: Vec<&Path> = if start_is_existing_dir {
        start.ancestors().collect()
    } else {
        start.ancestors().skip(1).collect()
    };

    for parent in candidates {
        let dot_git = parent.join(".git");
        let Ok(st) = fs::symlink_metadata(&dot_git) else {
            continue;
        };

        if st.file_type().is_dir() {
            let resolved_git = resolve_path_buf_safe(&dot_git, None).ok()?;
            let resolved_parent = resolve_path_buf_safe(parent, None).ok()?;
            let branch = read_git_head(&resolved_git);
            return Some(GitRepoInfo {
                root: resolved_parent.clone(),
                git_dir: resolved_git.clone(),
                common_dir: resolved_git,
                main_root: resolved_parent,
                is_linked: false,
                wt_name: String::new(),
                branch,
            });
        }

        if st.file_type().is_file() {
            let content = fs::read_to_string(&dot_git).ok()?;
            let mut gitdir_raw = "";
            for line in content.lines() {
                if line
                    .as_bytes()
                    .get(..7)
                    .is_some_and(|p| p.eq_ignore_ascii_case(b"gitdir:"))
                {
                    gitdir_raw = line[7..].trim();
                    break;
                }
            }
            if gitdir_raw.is_empty() || gitdir_raw.contains('\0') {
                return None;
            }
            let gd = safe_expanduser(gitdir_raw);
            let joined = if gd.is_absolute() {
                gd
            } else {
                parent.join(gd)
            };
            let gitdir_path = resolve_path_buf_safe(&joined, None).ok()?;
            let parts = path_components_str(&gitdir_path);

            let mut common_dir = gitdir_path.clone();
            if let Ok(cd_raw) = fs::read_to_string(gitdir_path.join("commondir")) {
                let trimmed = cd_raw.trim();
                if !trimmed.is_empty() && !trimmed.contains('\0') {
                    let cd_path = safe_expanduser(trimmed);
                    let cd_joined = if cd_path.is_absolute() {
                        cd_path
                    } else {
                        gitdir_path.join(cd_path)
                    };
                    if let Ok(res) = resolve_path_buf_safe(&cd_joined, None) {
                        common_dir = res;
                    }
                }
            } else if parts.len() >= 3
                && parts[parts.len() - 2] == "worktrees"
                && parts[parts.len() - 3] == ".git"
                && let Some(p1) = gitdir_path.parent()
                && let Some(p2) = p1.parent()
                && let Ok(res) = resolve_path_buf_safe(p2, None)
            {
                common_dir = res;
            }

            let is_linked = parts.len() >= 2 && parts[parts.len() - 2] == "worktrees";
            let resolved_parent = resolve_path_buf_safe(parent, None).ok()?;
            let branch = read_git_head(&gitdir_path);

            if is_linked {
                let main_root_raw = if common_dir.file_name().is_some_and(|n| n == ".git") {
                    common_dir.parent().unwrap_or(&common_dir).to_path_buf()
                } else if parts.len() >= 3 && parts[parts.len() - 3] == ".git" {
                    gitdir_path
                        .parent()
                        .and_then(Path::parent)
                        .and_then(Path::parent)
                        .unwrap_or(&common_dir)
                        .to_path_buf()
                } else {
                    common_dir.clone()
                };
                let main_root =
                    resolve_path_buf_safe(&main_root_raw, None).unwrap_or(main_root_raw);
                let wt_name = parts.last().cloned().unwrap_or_default();
                return Some(GitRepoInfo {
                    root: resolved_parent,
                    git_dir: gitdir_path,
                    common_dir,
                    main_root,
                    is_linked: true,
                    wt_name,
                    branch,
                });
            }

            return Some(GitRepoInfo {
                root: resolved_parent.clone(),
                git_dir: gitdir_path,
                common_dir,
                main_root: resolved_parent,
                is_linked: false,
                wt_name: String::new(),
                branch,
            });
        }
    }

    None
}
