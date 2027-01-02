use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::fs_guard::{is_non_symlink_dir, resolve_canonical_with_tail};
use crate::model::{
    ArchiveError, ArchiveRecord, Completeness, ProcessChecker, SourceKind, UsageStatus,
    is_orca_conversation_db_rel_path, is_valid_lower_hex32, is_valid_lower_uuid,
    orca_session_dir_hash,
};

use super::launcher_match::{is_direct_session_archive_launcher, parse_ps_line};

const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(5);
const STDOUT_CAP_BYTES: usize = 4 * 1024 * 1024;
const STDERR_CAP_BYTES: usize = 256 * 1024;
const MAX_WRAPPER_ANCESTOR_HOPS: usize = 6;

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

fn collect_exempt_launcher_pids(
    self_pid: u32,
    proc_map: &HashMap<u32, (u32, &str)>,
) -> HashSet<u32> {
    let mut exempt = HashSet::from([self_pid]);
    let mut cur = self_pid;
    for _ in 0..MAX_WRAPPER_ANCESTOR_HOPS {
        let Some(&(ppid, _)) = proc_map.get(&cur) else {
            break;
        };
        if ppid <= 1 || exempt.contains(&ppid) {
            break;
        }
        let Some(&(_, parent_args)) = proc_map.get(&ppid) else {
            break;
        };
        if is_direct_session_archive_launcher(parent_args) {
            exempt.insert(ppid);
            cur = ppid;
        } else {
            break;
        }
    }
    exempt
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
    let mut entries = Vec::new();
    let mut proc_map: HashMap<u32, (u32, &str)> = HashMap::new();
    for line in out.stdout.lines() {
        match parse_ps_line(line) {
            Ok(None) => continue,
            Ok(Some((pid, ppid, args))) => {
                if pid == 0 {
                    continue;
                }
                entries.push((pid, args));
                proc_map.insert(pid, (ppid, args));
            }
            Err(()) => {
                return UsageStatus::Unknown("malformed ps pid/ppid line".to_string());
            }
        }
    }

    let exempt_pids = collect_exempt_launcher_pids(self_pid, &proc_map);
    for (pid, args) in entries {
        if exempt_pids.contains(&pid) {
            continue;
        }
        if !dir_str.is_empty() && args.contains(dir_str) {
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

fn check_paths_in_use_inner(
    target_dir: &Path,
    extra_files: &[PathBuf],
    match_tokens: &[String],
    allow_missing_target_dir: bool,
) -> UsageStatus {
    let self_pid = std::process::id();
    let lsof_bin = resolve_system_binary(&["/usr/sbin/lsof", "/usr/bin/lsof"], "lsof");
    let ps_bin = resolve_system_binary(&["/bin/ps", "/usr/bin/ps"], "ps");

    let dir_str = if allow_missing_target_dir {
        match fs::symlink_metadata(target_dir) {
            Ok(_) => {
                return UsageStatus::InUse(format!(
                    "restore target path already exists: {}",
                    target_dir.display()
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let Ok(resolved) = resolve_canonical_with_tail(target_dir) else {
                    return UsageStatus::Unknown(format!(
                        "cannot resolve canonical path for missing target '{}'",
                        target_dir.display()
                    ));
                };
                let s = resolved.to_string_lossy().into_owned();
                if s.is_empty() {
                    return UsageStatus::Unknown(format!(
                        "empty canonical path for missing target '{}'",
                        target_dir.display()
                    ));
                }
                s
            }
            Err(e) => {
                return UsageStatus::Unknown(format!(
                    "cannot inspect target dir '{}': {e}",
                    target_dir.display()
                ));
            }
        }
    } else {
        let Ok(canon_dir) = fs::canonicalize(target_dir) else {
            return UsageStatus::Unknown(format!(
                "cannot canonicalize target dir '{}'",
                target_dir.display()
            ));
        };
        let s = canon_dir.to_string_lossy().into_owned();
        if s.is_empty() {
            return UsageStatus::Unknown(format!(
                "empty canonical path for target dir '{}'",
                target_dir.display()
            ));
        }
        // 1. Directory handle check: `lsof -F pfn +D <dir>` (NO `--` before `+D`!)
        match run_command_bounded(lsof_bin, &["-F", "pfn", "+D", &s]) {
            Ok(out) => match check_lsof_output(&out, self_pid, &s) {
                UsageStatus::Free => {}
                other => return other,
            },
            Err(e) => return UsageStatus::Unknown(e),
        }
        s
    };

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

    // 3. Process command-line inspection (`ps -axo pid=,ppid=,args=`)
    match run_command_bounded(ps_bin, &["-axo", "pid=,ppid=,args="]) {
        Ok(out) => check_ps_output(&out, self_pid, &dir_str, match_tokens),
        Err(e) => UsageStatus::Unknown(e),
    }
}

impl ProcessChecker for RealProcessChecker {
    fn check_paths_in_use(
        &self,
        target_dir: &Path,
        extra_files: &[PathBuf],
        match_tokens: &[String],
    ) -> UsageStatus {
        check_paths_in_use_inner(target_dir, extra_files, match_tokens, false)
    }

    fn check_restore_target_in_use(
        &self,
        target_dir: &Path,
        extra_files: &[PathBuf],
        match_tokens: &[String],
    ) -> UsageStatus {
        check_paths_in_use_inner(target_dir, extra_files, match_tokens, true)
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

pub(crate) fn continuity_note_for_record(rec: &ArchiveRecord) -> String {
    match rec.source {
        SourceKind::Orca => {
            let has_conv_db = rec.policy_version >= 4
                && rec.completeness == Completeness::Full
                && rec
                    .source_snapshot
                    .files
                    .iter()
                    .any(|f| is_orca_conversation_db_rel_path(&f.rel_path));
            if has_conv_db {
                "Orca: conversations/*.db resume state is included in this archive; after pruning, run `restore <id> --in-place` to restore in-place chat resume.".to_string()
            } else {
                "Orca: this archive does not include conversations/*.db resume state; full transcript & media remain restorable via `--out`, but in-place chat resume is not available.".to_string()
            }
        }
        SourceKind::AgyCli => {
            "agy-cli: removes only brain/<uuid> while keeping sibling conversations/<uuid>.db untouched.".to_string()
        }
        SourceKind::Codex => "codex: not prunable.".to_string(),
    }
}

#[cfg(test)]
#[path = "process_check_tests.rs"]
mod tests;
