use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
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
const STDOUT_CAP_BYTES: usize = 4 * 1024 * 1024;
const STDERR_CAP_BYTES: usize = 256 * 1024;

pub struct RealProcessChecker;

struct CmdOutput {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    truncated: bool,
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
}

fn resolve_system_binary<'a>(candidates: &[&'a str], fallback: &'a str) -> &'a str {
    for &c in candidates {
        if is_executable_file(Path::new(c)) {
            return c;
        }
    }
    fallback
}

fn read_and_drain_pipe<R: Read>(mut pipe: R, limit: usize) -> io::Result<(Vec<u8>, bool)> {
    let mut buf = Vec::new();
    (&mut pipe).take(limit as u64 + 1).read_to_end(&mut buf)?;
    let truncated = buf.len() > limit;
    if truncated {
        buf.truncate(limit);
        // Drain remaining bytes to EOF so the child never receives SIGPIPE!
        io::copy(&mut pipe, &mut io::sink())?;
    }
    Ok((buf, truncated))
}

fn run_command_bounded_with_limits(
    program: &str,
    args: &[&str],
    timeout: Duration,
    stdout_cap: usize,
    stderr_cap: usize,
) -> Result<CmdOutput, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn {program} failed: {e}"))?;

    let out_pipe = child.stdout.take().ok_or("missing stdout pipe")?;
    let err_pipe = child.stderr.take().ok_or("missing stderr pipe")?;
    let out_handle = std::thread::spawn(move || read_and_drain_pipe(out_pipe, stdout_cap));
    let err_handle = std::thread::spawn(move || read_and_drain_pipe(err_pipe, stderr_cap));

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_handle.join();
                    let _ = err_handle.join();
                    return Err(format!("{program} timed out after {:?}", timeout));
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{program} wait failed: {e}"));
            }
        }
    };

    let (out_bytes, out_trunc) = out_handle
        .join()
        .map_err(|_| format!("{program} stdout reader thread panicked"))?
        .map_err(|e| format!("{program} stdout read failed: {e}"))?;
    let (err_bytes, err_trunc) = err_handle
        .join()
        .map_err(|_| format!("{program} stderr reader thread panicked"))?
        .map_err(|e| format!("{program} stderr read failed: {e}"))?;

    Ok(CmdOutput {
        code: status.code(),
        stdout: String::from_utf8_lossy(&out_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&err_bytes).into_owned(),
        truncated: out_trunc || err_trunc,
    })
}

fn run_command_bounded(program: &str, args: &[&str]) -> Result<CmdOutput, String> {
    run_command_bounded_with_limits(
        program,
        args,
        SUBPROCESS_TIMEOUT,
        STDOUT_CAP_BYTES,
        STDERR_CAP_BYTES,
    )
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
    if out.truncated {
        return UsageStatus::Unknown(format!("lsof output truncated on {label}"));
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

fn check_ps_output(
    out: &CmdOutput,
    self_pid: u32,
    dir_str: &str,
    match_tokens: &[String],
) -> UsageStatus {
    if out.code != Some(0) {
        return UsageStatus::Unknown(format!(
            "ps exited with {:?}: {}",
            out.code,
            out.stderr.trim()
        ));
    }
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
        if args.contains(dir_str) {
            return UsageStatus::InUse(format!("running process pid {pid} references target path"));
        }
        for tok in match_tokens {
            if !tok.is_empty() && args.contains(tok.as_str()) {
                return UsageStatus::InUse(format!(
                    "running process pid {pid} matches session token '{tok}'"
                ));
            }
        }
    }
    if out.truncated {
        return UsageStatus::Unknown("ps output truncated".to_string());
    }
    UsageStatus::Free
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
        let lsof_bin = resolve_system_binary(&["/usr/sbin/lsof", "/usr/bin/lsof"], "lsof");
        let ps_bin = resolve_system_binary(&["/bin/ps", "/usr/bin/ps"], "ps");

        // 1. Directory handle check: `lsof -F pfn +D <dir>` (NO `--` before `+D`!)
        match run_command_bounded(lsof_bin, &["-F", "pfn", "+D", &dir_str]) {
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
            match run_command_bounded(lsof_bin, &["-F", "pfn", "--", &f_str]) {
                Ok(out) => match check_lsof_output(&out, self_pid, &f_str) {
                    UsageStatus::Free => {}
                    other => return other,
                },
                Err(e) => return UsageStatus::Unknown(e),
            }
        }

        // 3. Process command-line inspection (`ps -axo pid=,args=`)
        match run_command_bounded(ps_bin, &["-axo", "pid=,args="]) {
            Ok(out) => check_ps_output(&out, self_pid, &dir_str, match_tokens),
            Err(e) => UsageStatus::Unknown(e),
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_drain_handles_exact_plus1_and_large_without_sigpipe_and_marks_unknown() {
        let cap = 1024usize;
        for (count, expect_trunc) in [(cap, false), (cap + 1, true), (cap * 64, true)] {
            let cmd = format!("head -c {count} /dev/zero | tr '\\0' 'a'");
            let out = run_command_bounded_with_limits(
                "/bin/sh",
                &["-c", &cmd],
                Duration::from_secs(4),
                cap,
                1024,
            )
            .expect("bounded command runs cleanly");
            assert_eq!(out.code, Some(0), "child must exit 0 without SIGPIPE");
            assert_eq!(out.truncated, expect_trunc);
            if expect_trunc {
                assert!(matches!(
                    check_lsof_output(&out, 0, "test"),
                    UsageStatus::Unknown(_)
                ));
                assert!(matches!(
                    check_ps_output(&out, 0, "/nonexistent", &[]),
                    UsageStatus::Unknown(_)
                ));
            }
        }
    }

    #[test]
    fn bounded_command_enforces_timeout_on_infinite_output() {
        let err = run_command_bounded_with_limits(
            "/bin/sh",
            &["-c", "while true; do printf 'aaaaaaaaaaaa\\n'; done"],
            Duration::from_millis(250),
            512,
            512,
        )
        .err()
        .expect("infinite producer must time out");
        assert!(err.contains("timed out"));
    }
}
