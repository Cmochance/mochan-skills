//! L2 native process-tree inspection (`libproc`/sysctl on macOS, `/proc` on Linux)
//! with 1:1 `ORCA_AGENT_SESSION_ID` attribution and cross-session `(dev, ino)` writable FD dedup.

#[cfg(target_os = "linux")]
#[path = "proc_linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "proc_macos.rs"]
mod platform;

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod platform {
    use super::{IncompleteReason, RawProcInfo};
    use std::path::Path;
    pub(super) fn snapshot_all(_: &Path, _: &Path) -> Result<Vec<RawProcInfo>, IncompleteReason> {
        Err(IncompleteReason::Other("unsupported_platform".to_string()))
    }
}

use crate::model::{
    IncompleteReason, LeafProcState, ObservationStatus, ProcessTreeSample, ToolRole,
    WritableOpenFile, classify_leaf_command,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub trait ProcessInspector {
    fn collect_snapshot(
        &self,
        target_chat_ids: &[String],
        codex_sessions_dir: &Path,
        xdg_cache_home: &Path,
        now_ms: u64,
    ) -> BTreeMap<String, ProcessTreeSample>;
}

#[derive(Debug, Clone, Default)]
pub struct SystemProcessInspector;

#[derive(Debug, Clone)]
pub(crate) struct RawProcInfo {
    pub pid: u32,
    pub ppid: u32,
    pub start_time_us: u64,
    pub exe_path: String,
    pub argv: Vec<String>,
    pub session_env_id: Option<String>,
    pub cpu_total_ns: u64,
    pub cwd_path: Option<PathBuf>,
    pub writable_files: Vec<WritableOpenFile>,
    pub open_lock_paths: Vec<String>,
}

/// Extracts lowercase `ORCA_AGENT_SESSION_ID` from NUL-delimited environment bytes.
pub fn parse_env_session_id(env_bytes: &[u8]) -> Option<String> {
    for entry in env_bytes.split(|&b| b == 0) {
        if let Some(val) = entry.strip_prefix(b"ORCA_AGENT_SESSION_ID=")
            && let Ok(s) = std::str::from_utf8(val)
        {
            let t = s.trim();
            if t.len() == 36 && t.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
                return Some(t.to_ascii_lowercase());
            }
        }
    }
    None
}

/// Cross-session `(dev, ino)` exclusive writable file deduplication.
pub fn filter_exclusive_writable_files(by_session: &mut BTreeMap<String, Vec<WritableOpenFile>>) {
    let mut owners: BTreeMap<(u64, u64), BTreeSet<String>> = BTreeMap::new();
    for (sid, files) in by_session.iter() {
        for f in files {
            owners
                .entry((f.dev, f.ino))
                .or_default()
                .insert(sid.clone());
        }
    }
    for files in by_session.values_mut() {
        let mut seen = BTreeSet::new();
        files.retain(|f| {
            let k = (f.dev, f.ino);
            owners.get(&k).is_some_and(|s| s.len() == 1) && seen.insert(k)
        });
    }
}

pub(crate) fn canonical_or_raw(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

pub(crate) fn detect_xdg_cargo_lock(
    path: &Path,
    xdg_canon: &Path,
    xdg_raw: &Path,
) -> Option<String> {
    let rel = path
        .strip_prefix(xdg_canon)
        .or_else(|_| path.strip_prefix(xdg_raw))
        .ok()?;
    let parts: Vec<&str> = rel
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect();
    if parts.len() == 4
        && parts[0] == "e2b-rust"
        && parts[2] == "cargo-target"
        && parts[3] == "cargo.lock"
        && !parts[1].is_empty()
        && parts[1]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Some(format!(
            "xdg-cache:e2b-rust/{}/cargo-target/cargo.lock",
            parts[1]
        ));
    }
    None
}

pub(crate) fn is_codex_jsonl(path: &Path, codex_canon: &Path, codex_raw: &Path) -> bool {
    (path.starts_with(codex_canon) || path.starts_with(codex_raw))
        && path.extension().and_then(|e| e.to_str()) == Some("jsonl")
}

fn incomplete_sample(now_ms: u64, reason: IncompleteReason) -> ProcessTreeSample {
    ProcessTreeSample {
        at_ms: now_ms,
        status: ObservationStatus::Incomplete(reason),
        leaf_procs: Vec::new(),
        writable_files: Vec::new(),
        open_lock_paths: Vec::new(),
        cwd_paths: Vec::new(),
    }
}

fn assemble_samples(
    all_procs: &[RawProcInfo],
    target_chat_ids: &[String],
    now_ms: u64,
) -> BTreeMap<String, ProcessTreeSample> {
    let mut by_pid = BTreeMap::new();
    let mut children_map: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    let mut roots_by_session: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    for p in all_procs {
        by_pid.insert(p.pid, p);
        children_map.entry(p.ppid).or_default().push(p.pid);
        if let Some(sid) = &p.session_env_id {
            roots_by_session.entry(sid.clone()).or_default().push(p.pid);
        }
    }

    let mut tree_pids_by_session = BTreeMap::new();
    let mut writable_by_session = BTreeMap::new();
    for (sid, roots) in &roots_by_session {
        let mut visited = BTreeSet::new();
        let mut stack = roots.clone();
        while let Some(pid) = stack.pop() {
            if !visited.insert(pid) {
                continue;
            }
            let Some(parent) = by_pid.get(&pid) else {
                continue;
            };
            if let Some(kids) = children_map.get(&pid) {
                for &kpid in kids {
                    if let Some(kid) = by_pid.get(&kpid)
                        && kid.start_time_us >= parent.start_time_us
                        && kid.session_env_id.as_deref().is_none_or(|k| k == sid)
                    {
                        stack.push(kpid);
                    }
                }
            }
        }
        let wfiles: Vec<_> = visited
            .iter()
            .filter_map(|p| by_pid.get(p))
            .flat_map(|i| i.writable_files.iter().cloned())
            .collect();
        tree_pids_by_session.insert(sid.clone(), visited);
        writable_by_session.insert(sid.clone(), wfiles);
    }
    filter_exclusive_writable_files(&mut writable_by_session);

    let mut out = BTreeMap::new();
    for raw_id in target_chat_ids {
        let sid = raw_id.to_ascii_lowercase();
        let Some(tree_pids) = tree_pids_by_session.get(&sid) else {
            out.insert(
                sid,
                incomplete_sample(now_ms, IncompleteReason::RootNotFound),
            );
            continue;
        };
        let mut classified = BTreeMap::new();
        for &pid in tree_pids {
            if let Some(info) = by_pid.get(&pid) {
                classified.insert(pid, classify_leaf_command(&info.exe_path, &info.argv));
            }
        }
        let has_biz_descendant = |root_pid: u32| -> bool {
            let mut seen = BTreeSet::from([root_pid]);
            let mut stack = vec![root_pid];
            while let Some(cur) = stack.pop() {
                let Some(kids) = children_map.get(&cur) else {
                    continue;
                };
                for &k in kids {
                    if tree_pids.contains(&k) && seen.insert(k) {
                        if classified
                            .get(&k)
                            .is_some_and(|(_, r, _)| *r != ToolRole::HostOrDaemonExcluded)
                        {
                            return true;
                        }
                        stack.push(k);
                    }
                }
            }
            false
        };
        let ancestor_has_grace = |leaf_pid: u32| -> bool {
            let mut seen = BTreeSet::new();
            let mut cur = leaf_pid;
            while tree_pids.contains(&cur) && seen.insert(cur) {
                if classified.get(&cur).is_some_and(|(_, _, g)| *g) {
                    return true;
                }
                let Some(info) = by_pid.get(&cur) else {
                    break;
                };
                if info.ppid == 0 || info.ppid == cur {
                    break;
                }
                cur = info.ppid;
            }
            false
        };
        let (mut leaves, mut locks, mut cwds) = (Vec::new(), BTreeSet::new(), BTreeSet::new());
        for &pid in tree_pids {
            let Some(info) = by_pid.get(&pid) else {
                continue;
            };
            locks.extend(info.open_lock_paths.iter().cloned());
            if let Some(cwd) = &info.cwd_path {
                cwds.insert(cwd.clone());
            }
            let Some((summary, role, _)) = classified.get(&pid) else {
                continue;
            };
            if *role != ToolRole::HostOrDaemonExcluded && !has_biz_descendant(pid) {
                leaves.push(LeafProcState {
                    pid: info.pid,
                    start_time_us: info.start_time_us,
                    command_summary: summary.clone(),
                    cpu_total_ns: info.cpu_total_ns,
                    spin_since_ms: None,
                    is_external_wait_grace: ancestor_has_grace(pid),
                    grace_started_at_ms: None,
                });
            }
        }
        leaves.sort_by_key(|l| (l.pid, l.start_time_us));
        out.insert(
            sid.clone(),
            ProcessTreeSample {
                at_ms: now_ms,
                status: ObservationStatus::Complete,
                leaf_procs: leaves,
                writable_files: writable_by_session.remove(&sid).unwrap_or_default(),
                open_lock_paths: locks.into_iter().collect(),
                cwd_paths: cwds.into_iter().collect(),
            },
        );
    }
    out
}

impl ProcessInspector for SystemProcessInspector {
    fn collect_snapshot(
        &self,
        target_chat_ids: &[String],
        codex_sessions_dir: &Path,
        xdg_cache_home: &Path,
        now_ms: u64,
    ) -> BTreeMap<String, ProcessTreeSample> {
        if target_chat_ids.is_empty() {
            return BTreeMap::new();
        }
        match platform::snapshot_all(codex_sessions_dir, xdg_cache_home) {
            Ok(all) => assemble_samples(&all, target_chat_ids, now_ms),
            Err(r) => target_chat_ids
                .iter()
                .map(|id| {
                    (
                        id.to_ascii_lowercase(),
                        incomplete_sample(now_ms, r.clone()),
                    )
                })
                .collect(),
        }
    }
}

#[cfg(any(target_os = "macos", test))]
fn is_posix_env_kv(tok: &[u8]) -> bool {
    let Some(eq) = tok.iter().position(|&b| b == b'=') else {
        return false;
    };
    eq > 0
        && (tok[0].is_ascii_alphabetic() || tok[0] == b'_')
        && tok[1..eq]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

#[cfg(any(target_os = "macos", test))]
fn is_std_env_key(tok: &[u8]) -> bool {
    let Some(eq) = tok.iter().position(|&b| b == b'=') else {
        return false;
    };
    matches!(
        &tok[..eq],
        b"PATH"
            | b"HOME"
            | b"USER"
            | b"LOGNAME"
            | b"SHELL"
            | b"TMPDIR"
            | b"LANG"
            | b"TERM"
            | b"PWD"
    )
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn decode_procargs2_bytes(buf: &[u8]) -> (String, Vec<String>, Option<String>) {
    if buf.len() < 4 {
        return (String::new(), Vec::new(), None);
    }
    let argc = i32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]).max(0) as usize;
    let mut pos = 4;
    let exec_end = buf[pos..]
        .iter()
        .position(|&b| b == 0)
        .map_or(buf.len(), |i| pos + i);
    let exe = String::from_utf8_lossy(&buf[pos..exec_end]).to_string();
    pos = exec_end;
    while pos < buf.len() && buf[pos] == 0 {
        pos += 1;
    }
    let mut tokens: Vec<&[u8]> = Vec::new();
    for _ in 0..argc {
        if pos >= buf.len() {
            break;
        }
        let end = buf[pos..]
            .iter()
            .position(|&b| b == 0)
            .map_or(buf.len(), |i| pos + i);
        tokens.push(&buf[pos..end]);
        pos = end.saturating_add(1).min(buf.len());
    }
    let rem = buf.get(pos..).unwrap_or(&[]);
    let mut sid = parse_env_session_id(rem);
    let is_env_bin = Path::new(&exe)
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| n == "env");
    let mut arg_end = tokens.len();
    if !is_env_bin {
        if sid.is_some() {
            while arg_end > 1 && is_posix_env_kv(tokens[arg_end - 1]) {
                arg_end -= 1;
            }
        } else if let Some(tail) = tokens.get(1..)
            && tail.len() >= 2
            && tail.iter().all(|t| is_posix_env_kv(t))
            && tail.iter().any(|t| is_std_env_key(t))
        {
            for tok in tail {
                if let Some(found) = parse_env_session_id(tok) {
                    sid = Some(found);
                    break;
                }
            }
            arg_end = 1;
        }
    }
    let argv = tokens[..arg_end]
        .iter()
        .take(2)
        .map(|t| String::from_utf8_lossy(t).to_string())
        .collect();
    (exe, argv, sid)
}

#[cfg(test)]
#[path = "proc_inspect_tests.rs"]
mod tests;
