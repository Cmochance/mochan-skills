//! Git subprocess inspection and bounded untracked-file scanning for `commit_secrets`.

use std::collections::HashSet;
use std::fmt;
use std::fs::File;
use std::io::{self, ErrorKind, Read};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::commit_secrets::{
    CommitInvocation, MAX_UNTRACKED_FILE_BYTES, MAX_UNTRACKED_FILES, MAX_UNTRACKED_TOTAL_BYTES,
};
use crate::diff_scanner::{StagedFinding, scan_file_text, scan_staged_diff_text};

const BINARY_SNIFF_BYTES: usize = 8 * 1024;

#[derive(Debug)]
enum GitScanError {
    SpawnFailed {
        subcmd: &'static str,
        err: io::Error,
    },
    NonZeroExit {
        subcmd: &'static str,
        code: Option<i32>,
        stderr: String,
    },
}

impl fmt::Display for GitScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SpawnFailed { subcmd, err } => {
                write!(f, "failed to execute `git {subcmd}` ({err})")
            }
            Self::NonZeroExit {
                subcmd,
                code,
                stderr,
            } => {
                let status = code.map_or_else(|| "signal".to_string(), |c| format!("exit {c}"));
                let first_line = stderr
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .map(str::trim)
                    .unwrap_or("no stderr output");
                let summary: String = first_line.chars().take(200).collect();
                write!(f, "`git {subcmd}` failed ({status}: {summary})")
            }
        }
    }
}

fn run_git_output_in(
    repo_dir: &Path,
    explicit_git_dir: Option<&Path>,
    explicit_work_tree: Option<&Path>,
    subcmd: &'static str,
    configure: impl FnOnce(&mut Command),
) -> Result<Vec<u8>, GitScanError> {
    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "core.quotePath=false",
        "-C",
        &repo_dir.to_string_lossy(),
    ]);
    if let Some(gd) = explicit_git_dir {
        cmd.arg("--git-dir").arg(gd);
    }
    if let Some(wt) = explicit_work_tree {
        cmd.arg("--work-tree").arg(wt);
    }
    configure(&mut cmd);
    let out = cmd
        .output()
        .map_err(|err| GitScanError::SpawnFailed { subcmd, err })?;
    if !out.status.success() {
        return Err(GitScanError::NonZeroExit {
            subcmd,
            code: out.status.code(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        });
    }
    Ok(out.stdout)
}

fn run_git_diff(inv: &CommitInvocation, cached: bool) -> Result<String, GitScanError> {
    let subcmd = if cached { "diff --cached" } else { "diff" };
    let stdout = run_git_output_in(
        &inv.repo_dir,
        inv.explicit_git_dir.as_deref(),
        inv.explicit_work_tree.as_deref(),
        subcmd,
        |cmd| {
            cmd.arg("diff");
            if cached {
                cmd.arg("--cached");
            }
            cmd.args([
                "-U0",
                "--no-color",
                "--no-ext-diff",
                "--src-prefix=a/",
                "--dst-prefix=b/",
            ]);
        },
    )?;
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

/// Resolve the canonical absolute `.git` directory for a repo context (`-C` + optional
/// `--git-dir`). Used to match `git add` and `git commit` invocations targeting the same
/// repository across sibling subdirectories, relative `--git-dir`, and nested submodules.
pub(crate) fn resolve_canonical_git_dir(
    repo_dir: &Path,
    explicit_git_dir: Option<&Path>,
) -> Option<PathBuf> {
    let stdout = run_git_output_in(
        repo_dir,
        explicit_git_dir,
        None,
        "rev-parse --absolute-git-dir",
        |cmd| {
            cmd.args(["rev-parse", "--absolute-git-dir"]);
        },
    )
    .ok()?;
    let raw = String::from_utf8_lossy(&stdout).trim().to_string();
    if raw.is_empty() {
        return None;
    }
    let p = PathBuf::from(raw);
    Some(std::fs::canonicalize(&p).unwrap_or(p))
}

fn resolve_work_tree_root(inv: &CommitInvocation) -> Result<PathBuf, GitScanError> {
    if let Some(ref wt) = inv.explicit_work_tree {
        return Ok(wt.clone());
    }
    let stdout = run_git_output_in(
        &inv.repo_dir,
        inv.explicit_git_dir.as_deref(),
        None,
        "rev-parse --show-toplevel",
        |cmd| {
            cmd.args(["rev-parse", "--show-toplevel"]);
        },
    )?;
    let trimmed = String::from_utf8_lossy(&stdout).trim().to_string();
    Ok(if trimmed.is_empty() {
        inv.repo_dir.clone()
    } else {
        PathBuf::from(trimmed)
    })
}

fn run_git_ls_untracked(
    repo_dir: &Path,
    explicit_git_dir: Option<&Path>,
    explicit_work_tree: Option<&Path>,
    work_tree_root: &Path,
    add_all: bool,
    add_force: bool,
    raw_pathspecs: &[String],
) -> Result<Vec<(String, PathBuf)>, GitScanError> {
    let stdout = run_git_output_in(
        repo_dir,
        explicit_git_dir,
        explicit_work_tree,
        "ls-files --others",
        |cmd| {
            // `--full-name` always emits paths relative to the true work-tree root across all
            // `-C` subdirectory and `--work-tree` combinations.
            cmd.args(["ls-files", "--full-name", "-z", "--others"]);
            if !add_force {
                cmd.arg("--exclude-standard");
            }
            if add_all {
                cmd.args(["--", ":/"]);
            } else if !raw_pathspecs.is_empty() {
                cmd.arg("--");
                for spec in raw_pathspecs {
                    cmd.arg(spec);
                }
            }
        },
    )?;
    Ok(stdout
        .split(|&b| b == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let rel = String::from_utf8_lossy(entry).into_owned();
            let abs = work_tree_root.join(&rel);
            (rel.replace('\\', "/"), abs)
        })
        .collect())
}

enum UntrackedFileStatus {
    Scanned {
        findings: Vec<StagedFinding>,
        bytes: u64,
    },
    SkippedNonTextOrAbsent,
    ExceedsFileSize {
        file: String,
        size: u64,
    },
    IoError {
        file: String,
        detail: String,
    },
}

fn scan_untracked_file(rel: &str, path: &Path) -> UntrackedFileStatus {
    let io_err = |e: io::Error| UntrackedFileStatus::IoError {
        file: rel.to_string(),
        detail: e.to_string(),
    };
    let lstat = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return UntrackedFileStatus::SkippedNonTextOrAbsent;
        }
        Err(e) => return io_err(e),
    };
    if lstat.file_type().is_symlink() || !lstat.file_type().is_file() {
        return UntrackedFileStatus::SkippedNonTextOrAbsent;
    }

    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return UntrackedFileStatus::SkippedNonTextOrAbsent;
        }
        Err(e) => return io_err(e),
    };
    let fstat = match file.metadata() {
        Ok(m) => m,
        Err(e) => return io_err(e),
    };
    if !fstat.file_type().is_file() {
        return UntrackedFileStatus::SkippedNonTextOrAbsent;
    }
    #[cfg(unix)]
    if fstat.dev() != lstat.dev() || fstat.ino() != lstat.ino() {
        return UntrackedFileStatus::IoError {
            file: rel.to_string(),
            detail: "file identity changed between lstat and open".to_string(),
        };
    }

    // Sniff up to 8 KiB for NUL bytes (matching git's binary heuristic) so large binary assets
    // are skipped instead of tripping the text file size cap.
    let mut buf = Vec::new();
    if let Err(e) = file
        .by_ref()
        .take(BINARY_SNIFF_BYTES as u64)
        .read_to_end(&mut buf)
    {
        return io_err(e);
    }
    if buf.contains(&0) {
        return UntrackedFileStatus::SkippedNonTextOrAbsent;
    }
    if fstat.len() > MAX_UNTRACKED_FILE_BYTES {
        return UntrackedFileStatus::ExceedsFileSize {
            file: rel.to_string(),
            size: fstat.len(),
        };
    }

    let remaining_cap = MAX_UNTRACKED_FILE_BYTES.saturating_sub(buf.len() as u64) + 1;
    if let Err(e) = file.take(remaining_cap).read_to_end(&mut buf) {
        return io_err(e);
    }
    if buf.len() as u64 > MAX_UNTRACKED_FILE_BYTES {
        return UntrackedFileStatus::ExceedsFileSize {
            file: rel.to_string(),
            size: buf.len() as u64,
        };
    }

    let raw = String::from_utf8_lossy(&buf);
    UntrackedFileStatus::Scanned {
        findings: scan_file_text(rel, &raw),
        bytes: buf.len() as u64,
    }
}

fn format_findings_block(findings: &[StagedFinding]) -> (bool, String) {
    let summary: Vec<String> = findings
        .iter()
        .take(5)
        .map(|f| format!("{}:{} [{}] {}", f.file, f.line, f.kind, f.detail))
        .collect();
    (
        false,
        format!(
            "BLOCKED `git commit`: {} staged security/quality issue(s) found: {}. Remove hardcoded secrets/debugger before committing (set AGY_ALLOW_COMMIT_SECRETS=1 only for verified false positives).",
            findings.len(),
            summary.join("; ")
        ),
    )
}

fn format_scan_error_block(detail: &str) -> (bool, String) {
    (
        false,
        format!(
            "BLOCKED `git commit`: unable to verify commit contents ({detail}). Fix repository state or split `git add` and `git commit` into separate commands so staged diff can be scanned completely (set AGY_ALLOW_COMMIT_SECRETS=1 only for verified safe commits)."
        ),
    )
}

pub(crate) fn check_single_commit_invocation(inv: &CommitInvocation) -> (bool, String) {
    if inv.unresolved_dir {
        return format_scan_error_block(
            "unresolved working directory after dynamic or implicit `cd`",
        );
    }

    let mut findings = Vec::new();
    let mut incomplete_reason: Option<String> = None;

    match run_git_diff(inv, true) {
        Ok(cached_diff) => findings.extend(scan_staged_diff_text(&cached_diff)),
        Err(err) => return format_scan_error_block(&err.to_string()),
    }

    if inv.scan_unstaged {
        match run_git_diff(inv, false) {
            Ok(unstaged_diff) => findings.extend(scan_staged_diff_text(&unstaged_diff)),
            Err(err) => {
                return if !findings.is_empty() {
                    format_findings_block(&findings)
                } else {
                    format_scan_error_block(&err.to_string())
                };
            }
        }

        if inv.add_all || !inv.pending_adds.is_empty() {
            let work_tree_root = match resolve_work_tree_root(inv) {
                Ok(root) => root,
                Err(err) => {
                    return if !findings.is_empty() {
                        format_findings_block(&findings)
                    } else {
                        format_scan_error_block(&err.to_string())
                    };
                }
            };

            let mut seen = HashSet::new();
            let mut candidates: Vec<(String, PathBuf)> = Vec::new();
            let mut ls_err: Option<GitScanError> = None;

            if !inv.pending_adds.is_empty() {
                // Evaluate each `git add` with its own `(add_all, add_force, raw_pathspecs)` so
                // `git add -A && git add -f dist/app.js` never drops `--exclude-standard` globally.
                for pending in &inv.pending_adds {
                    if !pending.add_all && pending.raw_pathspecs.is_empty() {
                        continue;
                    }
                    match run_git_ls_untracked(
                        &pending.add_dir,
                        pending.explicit_git_dir.as_deref(),
                        pending.explicit_work_tree.as_deref(),
                        &work_tree_root,
                        pending.add_all,
                        pending.add_force,
                        &pending.raw_pathspecs,
                    ) {
                        Ok(entries) => {
                            for (rel, abs) in entries {
                                if seen.insert(abs.clone()) {
                                    candidates.push((rel, abs));
                                }
                            }
                        }
                        Err(e) => {
                            ls_err = Some(e);
                            break;
                        }
                    }
                }
            } else if inv.add_all {
                match run_git_ls_untracked(
                    &inv.repo_dir,
                    inv.explicit_git_dir.as_deref(),
                    inv.explicit_work_tree.as_deref(),
                    &work_tree_root,
                    true,
                    inv.add_force,
                    &[],
                ) {
                    Ok(entries) => {
                        for (rel, abs) in entries {
                            if seen.insert(abs.clone()) {
                                candidates.push((rel, abs));
                            }
                        }
                    }
                    Err(e) => ls_err = Some(e),
                }
            }

            if let Some(err) = ls_err {
                return if !findings.is_empty() {
                    format_findings_block(&findings)
                } else {
                    format_scan_error_block(&err.to_string())
                };
            }

            let total_candidates = candidates.len();
            if total_candidates > MAX_UNTRACKED_FILES {
                incomplete_reason = Some(format!(
                    "{total_candidates} untracked/added files exceed scan limit {MAX_UNTRACKED_FILES}"
                ));
            }

            let mut total_bytes = 0u64;
            for (rel, abs) in candidates.into_iter().take(MAX_UNTRACKED_FILES) {
                match scan_untracked_file(&rel, &abs) {
                    UntrackedFileStatus::Scanned {
                        findings: file_findings,
                        bytes,
                    } => {
                        findings.extend(file_findings);
                        total_bytes = total_bytes.saturating_add(bytes);
                        if total_bytes > MAX_UNTRACKED_TOTAL_BYTES {
                            incomplete_reason.get_or_insert_with(|| {
                                format!(
                                    "total untracked text scanned exceeded {} MiB limit",
                                    MAX_UNTRACKED_TOTAL_BYTES / (1024 * 1024)
                                )
                            });
                            break;
                        }
                    }
                    UntrackedFileStatus::SkippedNonTextOrAbsent => {}
                    UntrackedFileStatus::ExceedsFileSize { file, size } => {
                        incomplete_reason.get_or_insert_with(|| {
                            format!(
                                "untracked text file '{file}' is {} KiB (limit {} KiB)",
                                size.div_ceil(1024),
                                MAX_UNTRACKED_FILE_BYTES / 1024
                            )
                        });
                    }
                    UntrackedFileStatus::IoError { file, detail } => {
                        incomplete_reason.get_or_insert_with(|| {
                            format!("failed reading untracked file '{file}' ({detail})")
                        });
                    }
                }
            }
        }
    }

    if !findings.is_empty() {
        return format_findings_block(&findings);
    }
    if let Some(reason) = incomplete_reason {
        return format_scan_error_block(&reason);
    }
    (true, String::new())
}
