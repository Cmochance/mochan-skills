//! Git CLI subprocess helpers, porcelain worktree listing, and `git status -z` inspection.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Map, Value, json};

use wt_core::git_topo::read_git_head;
use wt_core::path_util::{resolve_path_safe, same_resolved_str, strip_rel_prefix};

const NESTED_CACHE_SAFE_DIRS: &[&str] = &["__pycache__", ".pytest_cache", "node_modules"];

#[derive(Debug, Clone)]
pub struct GitOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub fn run_git(repo_dir: &Path, args: &[&str]) -> Result<GitOutput, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .output()
        .map_err(|e| format!("failed to spawn git: {e}"))?;
    Ok(GitOutput {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

pub fn git_has_remote(main_root: &Path, remote: &str) -> bool {
    run_git(main_root, &["remote", "get-url", remote])
        .is_ok_and(|o| o.code == 0 && !o.stdout.trim().is_empty())
}

pub fn detect_base_branch(
    main_root: &Path,
    repo_cfg: &Value,
    explicit_base: Option<&str>,
) -> String {
    if let Some(eb) = explicit_base {
        let trimmed = eb.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    let configured = repo_cfg
        .get("default_base_branch")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("auto");
    if !configured.is_empty() && !configured.eq_ignore_ascii_case("auto") {
        return configured.to_string();
    }

    if let Ok(proc) = run_git(
        main_root,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    ) && proc.code == 0
    {
        let val = proc.stdout.trim();
        if !val.is_empty() {
            return val.strip_prefix("origin/").unwrap_or(val).to_string();
        }
    }

    for cand in ["main", "master"] {
        let ref_name = format!("refs/heads/{cand}");
        if run_git(main_root, &["show-ref", "--verify", "--quiet", &ref_name])
            .is_ok_and(|p| p.code == 0)
        {
            return cand.to_string();
        }
    }

    let cur = read_git_head(&main_root.join(".git"));
    if cur.is_empty() {
        "main".to_string()
    } else {
        cur
    }
}

#[derive(Debug, Clone)]
pub struct WorktreeEntry {
    pub path: String,
    pub head: String,
    pub branch: String,
    pub bare: bool,
    pub detached: bool,
    pub prunable: bool,
    pub is_main: bool,
}

impl WorktreeEntry {
    pub fn to_json(&self, session_active: bool) -> Value {
        let mut obj = Map::new();
        obj.insert("path".to_string(), Value::String(self.path.clone()));
        if !self.head.is_empty() {
            obj.insert("head".to_string(), Value::String(self.head.clone()));
        }
        if !self.branch.is_empty() {
            obj.insert("branch".to_string(), Value::String(self.branch.clone()));
        }
        if self.bare {
            obj.insert("bare".to_string(), Value::Bool(true));
        }
        if self.detached {
            obj.insert("detached".to_string(), Value::Bool(true));
        }
        if self.prunable {
            obj.insert("prunable".to_string(), Value::Bool(true));
        }
        obj.insert("is_main".to_string(), Value::Bool(self.is_main));
        obj.insert("session_active".to_string(), Value::Bool(session_active));
        Value::Object(obj)
    }
}

pub fn parse_worktree_list(main_root: &Path) -> Result<Vec<WorktreeEntry>, String> {
    let proc = run_git(main_root, &["worktree", "list", "--porcelain"])?;
    if proc.code != 0 {
        return Err(format!(
            "`git worktree list --porcelain` failed in {}: {}",
            main_root.display(),
            proc.stderr.trim()
        ));
    }

    let mut entries: Vec<WorktreeEntry> = Vec::new();
    let mut cur: Option<WorktreeEntry> = None;

    for line in proc.stdout.lines() {
        if line.trim().is_empty() {
            if let Some(e) = cur.take() {
                entries.push(e);
            }
            continue;
        }
        if let Some(raw_p) = line.strip_prefix("worktree ") {
            if let Some(e) = cur.take() {
                entries.push(e);
            }
            let resolved = resolve_path_safe(raw_p.trim(), None)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| raw_p.trim().to_string());
            cur = Some(WorktreeEntry {
                path: resolved,
                head: String::new(),
                branch: String::new(),
                bare: false,
                detached: false,
                prunable: false,
                is_main: false,
            });
        } else if let Some(ref mut e) = cur {
            if let Some(h) = line.strip_prefix("HEAD ") {
                e.head = h.trim().to_string();
            } else if let Some(b) = line.strip_prefix("branch ") {
                let ref_str = b.trim();
                e.branch = ref_str
                    .strip_prefix("refs/heads/")
                    .unwrap_or(ref_str)
                    .to_string();
            } else if line == "bare" {
                e.bare = true;
            } else if line == "detached" {
                e.detached = true;
            } else if line.starts_with("prunable") {
                e.prunable = true;
            }
        }
    }
    if let Some(e) = cur.take() {
        entries.push(e);
    }

    for e in &mut entries {
        e.is_main = same_resolved_str(&e.path, main_root);
    }
    Ok(entries)
}

#[derive(Debug, Clone, Default)]
pub struct WorktreeStatus {
    pub dirty: Vec<String>,
    pub untracked: Vec<String>,
    pub ignored_safe: Vec<String>,
    pub ignored_unsafe: Vec<String>,
}

/// Inspect dirty, untracked, safe-ignored, and unsafe-ignored files using `git status -z`.
pub fn inspect_worktree_status(
    wt_path: &Path,
    safe_ignored_dirs: &[String],
) -> Result<WorktreeStatus, String> {
    let proc = run_git(
        wt_path,
        &[
            "status",
            "-z",
            "--porcelain=v1",
            "--ignored=matching",
            "--untracked-files=all",
        ],
    )?;
    if proc.code != 0 {
        return Err(format!(
            "git status failed in {}: {}",
            wt_path.display(),
            proc.stderr.trim()
        ));
    }

    let norm_safe: Vec<String> = safe_ignored_dirs
        .iter()
        .map(|d| strip_rel_prefix(d).trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let mut status = WorktreeStatus::default();
    let tokens: Vec<&str> = proc.stdout.split('\0').collect();
    let mut i = 0usize;
    while i < tokens.len() {
        let entry = tokens[i];
        i += 1;
        let bytes = entry.as_bytes();
        if bytes.len() < 4 || !entry.is_char_boundary(2) || !entry.is_char_boundary(3) {
            continue;
        }
        let code = &entry[..2];
        let path_part = &entry[3..];
        let c0 = bytes[0];
        let c1 = bytes[1];
        if matches!(c0, b'R' | b'C') || matches!(c1, b'R' | b'C') {
            i += 1;
        }

        let is_dir = path_part.ends_with('/');
        let clean_rel = strip_rel_prefix(path_part)
            .trim_end_matches('/')
            .to_string();

        if code == "??" {
            status.untracked.push(path_part.to_string());
        } else if code == "!!" {
            let rel_parts: Vec<&str> = clean_rel.split('/').collect();
            let dir_parts: &[&str] = if is_dir {
                &rel_parts
            } else if rel_parts.len() > 1 {
                &rel_parts[..rel_parts.len() - 1]
            } else {
                &[]
            };
            let mut is_safe = false;
            for sd in &norm_safe {
                if let Some(nested) = sd.strip_prefix("**/") {
                    let nested_name = nested.trim_matches('/');
                    if !nested_name.is_empty() && dir_parts.contains(&nested_name) {
                        is_safe = true;
                        break;
                    }
                    continue;
                }
                if (is_dir && clean_rel == *sd) || clean_rel.starts_with(&format!("{sd}/")) {
                    is_safe = true;
                    break;
                }
                if NESTED_CACHE_SAFE_DIRS.contains(&sd.as_str()) && dir_parts.contains(&sd.as_str())
                {
                    is_safe = true;
                    break;
                }
            }
            if is_safe {
                status.ignored_safe.push(path_part.to_string());
            } else {
                status.ignored_unsafe.push(path_part.to_string());
            }
        } else {
            status.dirty.push(format!("{code} {path_part}"));
        }
    }

    Ok(status)
}

pub fn json_string_list(arr: Option<&Value>) -> Vec<String> {
    arr.and_then(Value::as_array)
        .map(|v| {
            v.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub fn entry_path_buf(entry: &WorktreeEntry) -> PathBuf {
    PathBuf::from(&entry.path)
}

pub fn default_safe_ignored_dirs() -> Vec<String> {
    json!([
        "build",
        "dist",
        ".build",
        "target",
        "node_modules",
        ".pytest_cache",
        "__pycache__",
        ".venv"
    ])
    .as_array()
    .map(|a| {
        a.iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    })
    .unwrap_or_default()
}
