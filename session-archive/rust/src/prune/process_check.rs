use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::fs_guard::is_non_symlink_dir;
use crate::model::{
    ArchiveError, ProcessChecker, SourceKind, UsageStatus, is_valid_lower_hex32,
    is_valid_lower_uuid, orca_session_dir_hash,
};

const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(5);

pub struct RealProcessChecker;

struct CmdOutput {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn run_command_bounded(program: &str, args: &[&str]) -> Result<CmdOutput, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn {program} failed: {e}"))?;

    let mut out_pipe = child.stdout.take().ok_or("missing stdout pipe")?;
    let mut err_pipe = child.stderr.take().ok_or("missing stderr pipe")?;
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = (&mut out_pipe).take(1024 * 1024).read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = (&mut err_pipe).take(256 * 1024).read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if start.elapsed() >= SUBPROCESS_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("{program} timed out after 5s"));
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(e) => return Err(format!("{program} wait failed: {e}")),
        }
    };
    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    Ok(CmdOutput {
        code: status.code(),
        stdout,
        stderr,
    })
}

fn check_lsof_output(out: &CmdOutput, self_pid: u32, label: &str) -> UsageStatus {
    // Parse stdout FIRST: macOS `lsof +D` may exit with code 1 while still printing `p<pid>` for read-only FDs!
    for line in out.stdout.lines() {
        if let Some(pid_str) = line.strip_prefix('p')
            && let Ok(pid) = pid_str.trim().parse::<u32>()
            && pid != self_pid
        {
            return UsageStatus::InUse(format!("open file handle held by pid {pid} on {label}"));
        }
    }
    if out.stdout.trim().is_empty()
        && out.stderr.trim().is_empty()
        && matches!(out.code, Some(0 | 1))
    {
        return UsageStatus::Free;
    }
    UsageStatus::Unknown(format!(
        "lsof indeterminate on {label}: code={:?}, stderr={}",
        out.code,
        out.stderr.trim()
    ))
}

impl ProcessChecker for RealProcessChecker {
    fn check_paths_in_use(
        &self,
        target_dir: &Path,
        extra_files: &[PathBuf],
        match_tokens: &[String],
    ) -> UsageStatus {
        let self_pid = std::process::id();
        let Ok(canon_dir) = fs::canonicalize(target_dir) else {
            return UsageStatus::Unknown(format!(
                "cannot canonicalize target dir '{}'",
                target_dir.display()
            ));
        };
        let dir_str = canon_dir.to_string_lossy().into_owned();

        // 1. Directory handle check: `lsof -F pfn +D <dir>` (NO `--` before `+D`!)
        match run_command_bounded("lsof", &["-F", "pfn", "+D", &dir_str]) {
            Ok(out) => match check_lsof_output(&out, self_pid, &dir_str) {
                UsageStatus::Free => {}
                other => return other,
            },
            Err(e) => return UsageStatus::Unknown(e),
        }

        // 2. Extra sibling files (e.g., agy-cli conversations/<uuid>.db)
        for ef in extra_files {
            if !ef.exists() {
                continue;
            }
            let Ok(canon_f) = fs::canonicalize(ef) else {
                return UsageStatus::Unknown(format!(
                    "cannot canonicalize sibling file '{}'",
                    ef.display()
                ));
            };
            let f_str = canon_f.to_string_lossy().into_owned();
            match run_command_bounded("lsof", &["-F", "pfn", "--", &f_str]) {
                Ok(out) => match check_lsof_output(&out, self_pid, &f_str) {
                    UsageStatus::Free => {}
                    other => return other,
                },
                Err(e) => return UsageStatus::Unknown(e),
            }
        }

        // 3. Process command-line inspection (`ps -axo pid=,args=`)
        match run_command_bounded("ps", &["-axo", "pid=,args="]) {
            Ok(out) if out.code == Some(0) => {
                for line in out.stdout.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let mut parts = trimmed.splitn(2, char::is_whitespace);
                    let pid = parts
                        .next()
                        .and_then(|p| p.trim().parse::<u32>().ok())
                        .unwrap_or(0);
                    if pid == 0 || pid == self_pid {
                        continue;
                    }
                    let args = parts.next().unwrap_or("");
                    if args.contains(&dir_str) {
                        return UsageStatus::InUse(format!(
                            "running process pid {pid} references target path"
                        ));
                    }
                    for tok in match_tokens {
                        if !tok.is_empty() && args.contains(tok.as_str()) {
                            return UsageStatus::InUse(format!(
                                "running process pid {pid} matches session token '{tok}'"
                            ));
                        }
                    }
                }
            }
            Ok(out) => {
                return UsageStatus::Unknown(format!(
                    "ps exited with {:?}: {}",
                    out.code,
                    out.stderr.trim()
                ));
            }
            Err(e) => return UsageStatus::Unknown(e),
        }

        UsageStatus::Free
    }
}

pub(crate) fn rederive_target_dir(
    cfg: &Config,
    source: SourceKind,
    raw_id: &str,
) -> Result<(PathBuf, Vec<PathBuf>, Vec<String>), ArchiveError> {
    match source {
        SourceKind::Orca => {
            let root = cfg.orca_agy_sessions_dir_path()?;
            let canon_root = fs::canonicalize(&root).map_err(|e| {
                ArchiveError::SafetyRefused(format!(
                    "cannot canonicalize orca_agy_sessions_dir '{}': {e}",
                    root.display()
                ))
            })?;
            let hash = orca_session_dir_hash(raw_id);
            if !is_valid_lower_hex32(&hash) {
                return Err(ArchiveError::SafetyRefused(
                    "derived orca session hash failed 32-hex check".to_string(),
                ));
            }
            let target = canon_root.join(&hash);
            Ok((target, Vec::new(), vec![hash]))
        }
        SourceKind::AgyCli => {
            if !is_valid_lower_uuid(raw_id) {
                return Err(ArchiveError::SafetyRefused(format!(
                    "agy-cli raw_id '{raw_id}' is not a valid lowercase 36-char UUID"
                )));
            }
            let root = cfg.agy_cli_dir_path()?;
            let canon_root = fs::canonicalize(&root).map_err(|e| {
                ArchiveError::SafetyRefused(format!(
                    "cannot canonicalize agy_cli_dir '{}': {e}",
                    root.display()
                ))
            })?;
            let brain_dir = canon_root.join("brain");
            if !is_non_symlink_dir(&brain_dir) {
                return Err(ArchiveError::SafetyRefused(format!(
                    "agy-cli brain dir missing or symlink: {}",
                    brain_dir.display()
                )));
            }
            let target = brain_dir.join(raw_id);
            let sibling_db = canon_root
                .join("conversations")
                .join(format!("{raw_id}.db"));
            Ok((target, vec![sibling_db], vec![raw_id.to_string()]))
        }
        SourceKind::Codex => Err(ArchiveError::InvalidArgs(
            "codex sessions are never eligible for prune".to_string(),
        )),
    }
}

pub(crate) fn continuity_note_for(source: SourceKind) -> String {
    match source {
        SourceKind::Orca => "Orca: removing this <hash> directory also removes unarchived conversations/*.db resume state; full transcript & media remain restorable from archive, but in-place chat resume is lost.".to_string(),
        SourceKind::AgyCli => "agy-cli: removes only brain/<uuid> while keeping sibling conversations/<uuid>.db untouched.".to_string(),
        SourceKind::Codex => "codex: not prunable.".to_string(),
    }
}
