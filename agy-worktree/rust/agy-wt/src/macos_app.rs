//! Safe macOS `.app` bundle discovery, process termination, and LaunchServices unregistration.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use wt_core::path_util::{is_path_within, resolve_path_buf_safe};

const LSREGISTER_PATH: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";

/// Find non-symlink `*.app` bundles strictly inside `build/` and `dist/` of a worktree.
pub fn find_macos_app_bundles(wt_path: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let Ok(norm_wt) = resolve_path_buf_safe(wt_path, None) else {
        return found;
    };

    for sub in ["build", "dist"] {
        let root = norm_wt.join(sub);
        let Ok(st) = fs::symlink_metadata(&root) else {
            continue;
        };
        if st.file_type().is_symlink() || !st.file_type().is_dir() {
            continue;
        }
        walk_app_bundles(&root, &norm_wt, &mut seen, &mut found);
    }
    found
}

fn walk_app_bundles(
    dir: &Path,
    norm_wt: &Path,
    seen: &mut HashSet<String>,
    found: &mut Vec<PathBuf>,
) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(Result::ok).map(|e| e.path()).collect();
    entries.sort();

    for cand in entries {
        let Ok(st) = fs::symlink_metadata(&cand) else {
            continue;
        };
        if st.file_type().is_symlink() || !st.file_type().is_dir() {
            continue;
        }
        let dname = cand
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if dname.ends_with(".app") {
            if let Ok(app_p) = resolve_path_buf_safe(&cand, None)
                && is_path_within(&app_p, norm_wt)
            {
                let key = app_p.display().to_string();
                if seen.insert(key) {
                    found.push(app_p);
                }
            }
            continue;
        }
        walk_app_bundles(&cand, norm_wt, seen, found);
    }
}

fn ancestor_pids(pid_to_ppid: &HashMap<i32, i32>, start_pid: i32) -> HashSet<i32> {
    let mut anc = HashSet::new();
    anc.insert(start_pid);
    let mut cur = start_pid;
    for _ in 0..64 {
        let Some(&parent) = pid_to_ppid.get(&cur) else {
            break;
        };
        if parent <= 1 || !anc.insert(parent) {
            break;
        }
        cur = parent;
    }
    anc
}

fn run_with_timeout(
    prog: &str,
    args: &[&str],
    timeout_ms: u64,
) -> Result<(i32, String, String), String> {
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let pgid = libc::pid_t::try_from(child.id()).ok().filter(|&p| p > 1);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);

    let out_pipe = child.stdout.take();
    let err_pipe = child.stderr.take();
    let (out_tx, out_rx) = std::sync::mpsc::channel();
    let (err_tx, err_rx) = std::sync::mpsc::channel();
    let _ = thread::spawn(move || {
        use std::io::Read;
        let mut buf = Vec::new();
        if let Some(p) = out_pipe {
            let _ = p.take(4 * 1024 * 1024).read_to_end(&mut buf);
        }
        let _ = out_tx.send(String::from_utf8_lossy(&buf).into_owned());
    });
    let _ = thread::spawn(move || {
        use std::io::Read;
        let mut buf = Vec::new();
        if let Some(p) = err_pipe {
            let _ = p.take(1024 * 1024).read_to_end(&mut buf);
        }
        let _ = err_tx.send(String::from_utf8_lossy(&buf).into_owned());
    });

    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    if let Some(p) = pgid {
                        // SAFETY: child owns process group `p` (`process_group(0)`) and `p > 1`.
                        unsafe {
                            libc::kill(-p, libc::SIGKILL);
                        }
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("timed out after {timeout_ms}ms"));
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                if let Some(p) = pgid {
                    // SAFETY: child owns process group `p` and `p > 1`.
                    unsafe {
                        libc::kill(-p, libc::SIGKILL);
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err(e.to_string());
            }
        }
    };
    let rem = deadline.saturating_duration_since(Instant::now());
    let stdout = out_rx.recv_timeout(rem).unwrap_or_default();
    let stderr = err_rx
        .recv_timeout(Duration::from_millis(100))
        .unwrap_or_default();
    Ok((status.code().unwrap_or(-1), stdout, stderr))
}

/// Terminate running apps whose executable lives strictly inside `wt_path`'s `.app`
/// and unregister LaunchServices entries.
pub fn cleanup_macos_app_bundles(wt_path: &Path, mode: Option<&Value>) -> Vec<String> {
    let mut notes = Vec::new();
    let explicit_false = matches!(mode, Some(Value::Bool(false)))
        || mode
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case("false"));
    if explicit_false {
        return notes;
    }
    let explicit_true = matches!(mode, Some(Value::Bool(true)))
        || mode
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case("true"));
    if !cfg!(target_os = "macos") && !explicit_true {
        return notes;
    }

    let apps = find_macos_app_bundles(wt_path);
    if apps.is_empty() {
        return notes;
    }

    let mut procs: Vec<(i32, i32, String)> = Vec::new();
    let mut pid_to_ppid: HashMap<i32, i32> = HashMap::new();
    match run_with_timeout("ps", &["-axww", "-o", "pid=,ppid=,comm="], 5_000) {
        Ok((0, stdout, _)) => {
            for line in stdout.lines() {
                let trimmed = line.trim();
                let mut iter = trimmed.splitn(3, char::is_whitespace);
                let Some(p_str) = iter.next().filter(|s| !s.is_empty()) else {
                    continue;
                };
                let rest = trimmed[p_str.len()..].trim_start();
                let Some(pp_end) = rest.find(char::is_whitespace) else {
                    continue;
                };
                let pp_str = &rest[..pp_end];
                let comm = rest[pp_end..].trim();
                if let (Ok(pid), Ok(ppid)) = (p_str.parse::<i32>(), pp_str.parse::<i32>()) {
                    procs.push((pid, ppid, comm.to_string()));
                    pid_to_ppid.insert(pid, ppid);
                }
            }
        }
        Ok((rc, _, stderr)) => {
            eprintln!(
                "Warning: ps failed (rc={rc}) while inspecting worktree apps: {}",
                stderr.trim()
            );
        }
        Err(exc) => {
            eprintln!("Warning: could not inspect running processes via ps: {exc}");
        }
    }

    let self_pid = std::process::id() as i32;
    let protected_pids = ancestor_pids(&pid_to_ppid, self_pid);

    for app_path in apps {
        let app_str = app_path.display().to_string();
        let app_name = app_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| app_str.clone());
        let exe_prefix = format!("{app_str}/");

        let mut sent_pids: Vec<i32> = Vec::new();
        for (pid, _, comm) in &procs {
            if protected_pids.contains(pid) || *pid <= 1 {
                continue;
            }
            if comm.starts_with(&exe_prefix) {
                // SAFETY: sending SIGTERM to verified non-ancestor PID belonging to worktree `.app/`.
                let rc = unsafe { libc::kill(*pid, libc::SIGTERM) };
                if rc == 0 {
                    sent_pids.push(*pid);
                } else {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() != Some(libc::ESRCH) {
                        eprintln!("Warning: failed to terminate PID {pid} ({app_name}): {err}");
                    }
                }
            }
        }

        if !sent_pids.is_empty() {
            let deadline = Instant::now() + Duration::from_secs(1);
            let mut alive: HashSet<i32> = sent_pids.iter().copied().collect();
            while !alive.is_empty() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(100));
                let snapshot: Vec<i32> = alive.iter().copied().collect();
                for pid in snapshot {
                    // SAFETY: signal 0 checks process liveness without sending a signal.
                    let rc = unsafe { libc::kill(pid, 0) };
                    if rc != 0 {
                        let raw = std::io::Error::last_os_error().raw_os_error();
                        if matches!(raw, Some(libc::ESRCH) | Some(libc::EPERM)) {
                            alive.remove(&pid);
                        }
                    }
                }
            }
            for pid in sent_pids {
                let status_txt = if !alive.contains(&pid) {
                    "terminated"
                } else {
                    "still running after SIGTERM"
                };
                notes.push(format!("Worktree app PID {pid} ({app_name}): {status_txt}"));
                if alive.contains(&pid) {
                    eprintln!(
                        "Warning: worktree app PID {pid} ({app_name}) did not exit within 1s"
                    );
                }
            }
        }

        let lsreg = Path::new(LSREGISTER_PATH);
        if lsreg.is_file() {
            match run_with_timeout(LSREGISTER_PATH, &["-u", &app_str], 10_000) {
                Ok((0, _, _)) => {
                    notes.push(format!("Unregistered LaunchServices entry: {app_str}"));
                }
                Ok((rc, _, stderr)) => {
                    let msg = format!(
                        "lsregister -u failed (rc={rc}) for {app_str}: {}",
                        stderr.trim()
                    );
                    eprintln!("Warning: {msg}");
                    notes.push(msg);
                }
                Err(exc) => {
                    let msg = format!("lsregister -u skipped for {app_str}: {exc}");
                    eprintln!("Warning: {msg}");
                    notes.push(msg);
                }
            }
        } else if cfg!(target_os = "macos") {
            eprintln!(
                "Warning: lsregister not found at {LSREGISTER_PATH}; skipping unregister for {app_str}"
            );
        }
    }

    notes
}
