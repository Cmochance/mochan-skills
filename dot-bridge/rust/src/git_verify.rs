//! Isolated worktree resolution, round baseline commit verification, and stateless snapshots.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::scanner::detect_ai_attribution;
use crate::state::TaskRecord;
use crate::{BridgeError, ExternalRunner};

const GIT_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone)]
pub struct WorktreeBaseline {
    pub worktree_path: PathBuf,
    pub expected_branch: String,
    pub baseline_head_sha: String,
    pub base_ref: String,
    pub resolved_base_sha: String,
}

#[derive(Debug, Clone)]
pub struct GitRoundReport {
    pub head_sha: String,
    pub branch: String,
    pub commits: Vec<Value>,
    pub round_diff_stat: String,
    pub base_diff_stat: String,
}

fn run_git(
    runner: &dyn ExternalRunner,
    cwd: &Path,
    args: &[&str],
) -> Result<(i32, String, String), BridgeError> {
    let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    let out = runner.run_cmd("git", &owned, Some(cwd), None, GIT_TIMEOUT)?;
    Ok((out.status, out.stdout, out.stderr))
}

fn validate_ref_input(base_ref: &str) -> Result<(), BridgeError> {
    if base_ref.is_empty()
        || base_ref.starts_with('-')
        || base_ref
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(BridgeError::new(
            "INVALID_BASE_REF",
            2,
            format!("invalid base ref '{base_ref}'"),
        ));
    }
    Ok(())
}

fn is_hex_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn resolve_commit_sha(
    runner: &dyn ExternalRunner,
    cwd: &Path,
    base_ref: &str,
) -> Result<String, BridgeError> {
    validate_ref_input(base_ref)?;
    let spec = format!("{base_ref}^{{commit}}");
    let (st, out, _) = run_git(
        runner,
        cwd,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &spec,
        ],
    )?;
    let sha = out.trim();
    if st != 0 || !is_hex_sha(sha) {
        return Err(BridgeError::new(
            "INVALID_BASE_REF",
            2,
            format!("failed resolving base_ref '{base_ref}' to a commit"),
        ));
    }
    Ok(sha.to_string())
}

fn git_ok(what: &str, r: (i32, String, String)) -> Result<String, BridgeError> {
    if r.0 != 0 {
        return Err(BridgeError::new(
            "GIT_VERIFY_ERROR",
            1,
            format!("git {what} failed (exit {}): {}", r.0, r.2.trim()),
        ));
    }
    Ok(r.1)
}

fn resolve_worktree_from_repo_branch(
    runner: &dyn ExternalRunner,
    repo: &Path,
    branch: &str,
) -> Result<PathBuf, BridgeError> {
    let (status, stdout, stderr) = run_git(runner, repo, &["worktree", "list", "--porcelain"])?;
    if status != 0 {
        return Err(BridgeError::new(
            "WORKTREE_INVALID",
            2,
            format!("git worktree list failed: {}", stderr.trim()),
        ));
    }
    let want_ref = format!("refs/heads/{branch}");
    let mut cur_path: Option<PathBuf> = None;
    let mut matched = Vec::new();
    for line in stdout.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            cur_path = Some(PathBuf::from(p.trim()));
        } else if let Some(b) = line.strip_prefix("branch ") {
            if b.trim() == want_ref
                && let Some(p) = cur_path.clone()
            {
                matched.push(p);
            }
        } else if line.trim().is_empty() {
            cur_path = None;
        }
    }
    match matched.len() {
        1 => Ok(matched.remove(0)),
        0 => Err(BridgeError::new(
            "WORKTREE_INVALID",
            2,
            format!("no git worktree found for branch '{branch}'"),
        )),
        _ => Err(BridgeError::new(
            "WORKTREE_INVALID",
            2,
            format!("multiple worktrees matched branch '{branch}'"),
        )),
    }
}

pub fn resolve_worktree_baseline(
    runner: &dyn ExternalRunner,
    worktree: Option<&Path>,
    repo: Option<&Path>,
    branch: Option<&str>,
    base_ref: &str,
) -> Result<WorktreeBaseline, BridgeError> {
    let has_wt = worktree.is_some();
    let has_rb = repo.is_some() || branch.is_some();
    if has_wt && has_rb {
        return Err(BridgeError::new(
            "WORKTREE_ARGS_CONFLICT",
            2,
            "specify either -C/--worktree OR (--repo and --branch), not both",
        ));
    }
    if !has_wt && !has_rb {
        return Err(BridgeError::new(
            "WORKTREE_REQUIRED",
            2,
            "dispatch requires -C/--worktree <dir> or (--repo <dir> --branch <branch>)",
        ));
    }
    let raw_wt = if let Some(wt) = worktree {
        wt.to_path_buf()
    } else {
        let Some(r) = repo else {
            return Err(BridgeError::new(
                "WORKTREE_REQUIRED",
                2,
                "--repo is required with --branch",
            ));
        };
        let Some(b) = branch else {
            return Err(BridgeError::new(
                "WORKTREE_REQUIRED",
                2,
                "--branch is required with --repo",
            ));
        };
        resolve_worktree_from_repo_branch(runner, r, b)?
    };

    let meta = fs::symlink_metadata(&raw_wt).map_err(|e| {
        BridgeError::new(
            "WORKTREE_INVALID",
            2,
            format!("worktree '{}' unavailable: {e}", raw_wt.display()),
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(BridgeError::new(
            "WORKTREE_INVALID",
            2,
            "worktree path must be a real non-symlink directory",
        ));
    }
    let wt_canon = fs::canonicalize(&raw_wt).map_err(|e| {
        BridgeError::new(
            "WORKTREE_INVALID",
            2,
            format!("cannot canonicalize worktree: {e}"),
        )
    })?;

    let (st_dir, git_dir, _) = run_git(
        runner,
        &wt_canon,
        &["rev-parse", "--path-format=absolute", "--git-dir"],
    )?;
    let (st_common, common_dir, _) = run_git(
        runner,
        &wt_canon,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    if st_dir != 0 || st_common != 0 || git_dir.trim().is_empty() {
        return Err(BridgeError::new(
            "WORKTREE_INVALID",
            2,
            "path is not a valid git worktree",
        ));
    }
    if git_dir.trim() == common_dir.trim() {
        return Err(BridgeError::new(
            "WORKTREE_INVALID",
            2,
            "refusing main repository root; must use an isolated linked git worktree",
        ));
    }

    let (st_br, br_out, _) = run_git(runner, &wt_canon, &["symbolic-ref", "--short", "HEAD"])?;
    if st_br != 0 {
        return Err(BridgeError::new(
            "WORKTREE_INVALID",
            2,
            "worktree HEAD is detached",
        ));
    }
    let expected_branch = br_out.trim().to_string();
    if matches!(expected_branch.as_str(), "main" | "master") {
        return Err(BridgeError::new(
            "WORKTREE_INVALID",
            2,
            format!("refusing default branch '{expected_branch}'; use a feature branch worktree"),
        ));
    }

    let (st_head, head_out, _) = run_git(runner, &wt_canon, &["rev-parse", "HEAD"])?;
    if st_head != 0 {
        return Err(BridgeError::new(
            "WORKTREE_INVALID",
            2,
            "failed resolving worktree HEAD",
        ));
    }
    let resolved_base_sha = resolve_commit_sha(runner, &wt_canon, base_ref)?;

    Ok(WorktreeBaseline {
        worktree_path: wt_canon,
        expected_branch,
        baseline_head_sha: head_out.trim().to_string(),
        base_ref: base_ref.to_string(),
        resolved_base_sha,
    })
}

pub fn verify_round_commits(
    runner: &dyn ExternalRunner,
    record: &TaskRecord,
) -> Result<GitRoundReport, BridgeError> {
    let wt = Path::new(&record.worktree_path);
    let (st_br, br_out, _) = run_git(runner, wt, &["symbolic-ref", "--short", "HEAD"])?;
    if st_br != 0 || br_out.trim() != record.expected_branch {
        return Err(BridgeError::new(
            "GIT_BRANCH_SWITCHED",
            1,
            format!(
                "worktree branch '{}' != expected '{}'",
                br_out.trim(),
                record.expected_branch
            ),
        ));
    }
    let current_branch = br_out.trim().to_string();

    let (st_head, head_out, _) = run_git(runner, wt, &["rev-parse", "HEAD"])?;
    if st_head != 0 {
        return Err(BridgeError::new(
            "GIT_VERIFY_ERROR",
            1,
            "failed reading HEAD",
        ));
    }
    let current_head = head_out.trim().to_string();
    if current_head == record.baseline_head_sha {
        return Err(BridgeError::new(
            "GIT_NO_ROUND_COMMITS",
            1,
            "HEAD is unchanged from dispatch baseline; no round commits produced",
        ));
    }

    let (st_anc, _, _) = run_git(
        runner,
        wt,
        &[
            "merge-base",
            "--is-ancestor",
            &record.baseline_head_sha,
            &current_head,
        ],
    )?;
    if st_anc != 0 {
        return Err(BridgeError::new(
            "GIT_NON_FAST_FORWARD",
            1,
            "baseline_head_sha is not an ancestor of current HEAD (history rewritten/rebased)",
        ));
    }

    let (st_porc, porc_out, _) = run_git(runner, wt, &["status", "--porcelain"])?;
    if st_porc != 0 || !porc_out.trim().is_empty() {
        return Err(BridgeError::new(
            "GIT_WORKTREE_DIRTY",
            1,
            "worktree has uncommitted or untracked files",
        ));
    }

    let range = format!("{}..HEAD", record.baseline_head_sha);
    let (st_body, full_bodies, _) = run_git(
        runner,
        wt,
        &["log", "--format=%B", "--end-of-options", &range],
    )?;
    if st_body != 0 {
        return Err(BridgeError::new(
            "GIT_VERIFY_ERROR",
            1,
            "failed reading full commit bodies",
        ));
    }
    if let Some(hit) = detect_ai_attribution(&full_bodies) {
        return Err(BridgeError::new(
            "GIT_AI_ATTRIBUTION_DETECTED",
            1,
            format!("AI attribution trailer detected in round commits: {hit}"),
        ));
    }

    let log_out = git_ok(
        "log",
        run_git(
            runner,
            wt,
            &["log", "--format=%H%x09%s", "--end-of-options", &range],
        )?,
    )?;
    let commits: Vec<Value> = log_out
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let mut it = l.splitn(2, '\t');
            json!({
                "sha": it.next().unwrap_or_default(),
                "subject": it.next().unwrap_or_default(),
            })
        })
        .collect();
    let round_stat = git_ok(
        "diff --stat (round)",
        run_git(runner, wt, &["diff", "--stat", "--end-of-options", &range])?,
    )?;
    if !is_hex_sha(&record.resolved_base_sha) {
        return Err(BridgeError::new(
            "STATE_CORRUPT",
            1,
            "resolved_base_sha is not a commit SHA",
        ));
    }
    let base_range = format!("{}...HEAD", record.resolved_base_sha);
    let base_stat = git_ok(
        "diff --stat (base)",
        run_git(
            runner,
            wt,
            &["diff", "--stat", "--end-of-options", &base_range],
        )?,
    )?;

    Ok(GitRoundReport {
        head_sha: current_head,
        branch: current_branch,
        commits,
        round_diff_stat: round_stat.trim().to_string(),
        base_diff_stat: base_stat.trim().to_string(),
    })
}

pub fn stateless_verify_snapshot(
    runner: &dyn ExternalRunner,
    worktree: &Path,
    base_ref: &str,
) -> Result<Value, BridgeError> {
    let (st_top, top_out, _) = run_git(runner, worktree, &["rev-parse", "--is-inside-work-tree"])?;
    if st_top != 0 || top_out.trim() != "true" {
        return Err(BridgeError::new(
            "WORKTREE_INVALID",
            2,
            "path is not inside a git work tree",
        ));
    }
    let base_sha = resolve_commit_sha(runner, worktree, base_ref)?;
    let (st_br, br_out, br_err) = run_git(
        runner,
        worktree,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
    )?;
    let branch = match st_br {
        0 => Value::String(br_out.trim().to_string()),
        1 => Value::Null,
        code => {
            return Err(BridgeError::new(
                "GIT_VERIFY_ERROR",
                1,
                format!("git symbolic-ref failed (exit {code}): {}", br_err.trim()),
            ));
        }
    };
    let head = git_ok(
        "rev-parse HEAD",
        run_git(runner, worktree, &["rev-parse", "HEAD"])?,
    )?;
    let porc = git_ok(
        "status --porcelain",
        run_git(runner, worktree, &["status", "--porcelain"])?,
    )?;
    let range = format!("{base_sha}...HEAD");
    let stat = git_ok(
        "diff --stat",
        run_git(
            runner,
            worktree,
            &["diff", "--stat", "--end-of-options", &range],
        )?,
    )?;
    Ok(json!({
        "ok": true,
        "mode": "stateless_snapshot",
        "round_completed": false,
        "worktree_path": worktree.to_string_lossy(),
        "branch": branch,
        "head_sha": head.trim(),
        "clean": porc.trim().is_empty(),
        "resolved_base_sha": base_sha,
        "base_diff_stat": stat.trim(),
    }))
}
