//! L2 session-scoped I/O heartbeat & read-only build-lock observation.

use crate::fs_guard::{
    VerifiedDir, read_regular_head, stat_entry_nofollow, stat_path_nofollow,
    try_list_verified_dir_names, validate_clean_abs_path,
};
use crate::hash::sha256_hex;
use crate::model::{IoHeartbeatSample, ProcessTreeSample};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const MAX_LOG_HEAD_BYTES: usize = 32 * 1024;
const MAX_FSTATAT_BUDGET: usize = 128;

const REPO_LOCK_CANDIDATES: &[&str] = &[
    ".build/alyse-make.lock",
    ".build/e2b-cargo.lock",
    ".cargo-target/cargo.lock",
    "target/.e2b-cargo.lock",
];

#[derive(Debug, Clone)]
pub struct ObserverPaths {
    pub home_dir: PathBuf,
    pub orca_app_support_dir: PathBuf,
    pub codex_sessions_dir: PathBuf,
    pub trusted_workspace_roots: Vec<PathBuf>,
}

pub trait WorkspaceObserver {
    fn observe(
        &self,
        bot_chat_id: &str,
        agent_kind: &str,
        proc_sample: &ProcessTreeSample,
        paths: &ObserverPaths,
    ) -> IoHeartbeatSample;
}

#[derive(Debug, Clone, Default)]
pub struct SystemWorkspaceObserver;

fn canonical_or_raw(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn collect_agy_session_logs(
    bot_chat_id: &str,
    orca_app_support_dir: &Path,
    records: &mut Vec<String>,
    first_log_out: &mut Option<PathBuf>,
    budget: &mut usize,
) {
    let slot_hex = sha256_hex(bot_chat_id.to_ascii_lowercase().as_bytes());
    let slot = &slot_hex[..32];
    let brain_path = orca_app_support_dir
        .join("agy-sessions")
        .join(slot)
        .join("brain");
    let Ok(brain_dir) = VerifiedDir::open_existing(&brain_path) else {
        return;
    };
    let Ok(convs) = try_list_verified_dir_names(&brain_dir) else {
        return;
    };
    for conv in convs {
        if *budget == 0 {
            break;
        }
        *budget -= 1;
        let Ok(Some(conv_dir)) = brain_dir.open_child_dir_skip_regular(&conv) else {
            continue;
        };
        let Ok(Some(sysgen)) = conv_dir.open_child_dir_skip_regular(".system_generated") else {
            continue;
        };
        if let Ok(Some(logs_dir)) = sysgen.open_child_dir_skip_regular("logs")
            && *budget > 0
        {
            *budget -= 1;
            if let Ok(st) = stat_entry_nofollow(&logs_dir, "transcript.jsonl")
                && st.exists
                && st.is_regular
            {
                records.push(format!("agy:{conv}/transcript:{}:{}", st.len, st.mtime_ns));
                if first_log_out.is_none() {
                    *first_log_out = Some(
                        brain_path
                            .join(&conv)
                            .join(".system_generated/logs/transcript.jsonl"),
                    );
                }
            }
        }
        if let Ok(Some(tasks_dir)) = sysgen.open_child_dir_skip_regular("tasks")
            && let Ok(names) = try_list_verified_dir_names(&tasks_dir)
        {
            for name in names {
                if *budget == 0 {
                    break;
                }
                if !name.ends_with(".log") {
                    continue;
                }
                *budget -= 1;
                if let Ok(st) = stat_entry_nofollow(&tasks_dir, &name)
                    && st.exists
                    && st.is_regular
                {
                    records.push(format!("agy:{conv}/task/{name}:{}:{}", st.len, st.mtime_ns));
                }
            }
        }
    }
}

fn collect_codex_session_logs(
    proc_sample: &ProcessTreeSample,
    codex_sessions_dir: &Path,
    records: &mut Vec<String>,
    first_log_out: &mut Option<PathBuf>,
    budget: &mut usize,
) {
    let codex_canon = canonical_or_raw(codex_sessions_dir);
    for wf in &proc_sample.writable_files {
        if *budget == 0 {
            break;
        }
        let in_codex = wf.path.starts_with(&codex_canon) || wf.path.starts_with(codex_sessions_dir);
        let is_jsonl = wf
            .path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e == "jsonl");
        if !in_codex || !is_jsonl {
            continue;
        }
        *budget -= 1;
        if let Ok(st) = stat_path_nofollow(&wf.path)
            && st.exists
            && st.is_regular
        {
            records.push(format!(
                "codex:{}:{}:{}:{}",
                wf.dev, wf.ino, st.len, st.mtime_ns
            ));
            if first_log_out.is_none() {
                *first_log_out = Some(wf.path.clone());
            }
        }
    }
}

fn extract_paths_from_head(head: &[u8], roots: &[(PathBuf, PathBuf)], out: &mut BTreeSet<PathBuf>) {
    let text = String::from_utf8_lossy(head);
    for (raw_root, canon_root) in roots {
        for needle in [raw_root.to_string_lossy(), canon_root.to_string_lossy()] {
            if needle.is_empty() {
                continue;
            }
            let mut offset = 0usize;
            while let Some(pos) = text[offset..].find(needle.as_ref()) {
                let start = offset + pos;
                let rest = &text[start..];
                let end = rest
                    .find(|c: char| {
                        c.is_whitespace()
                            || matches!(
                                c,
                                '"' | '\'' | '\\' | ')' | ']' | '}' | ',' | ';' | '<' | '>'
                            )
                    })
                    .unwrap_or(rest.len());
                let cand = &rest[..end];
                if validate_clean_abs_path(cand).is_ok() {
                    out.insert(PathBuf::from(cand));
                }
                offset = start + needle.len();
                if out.len() >= 16 {
                    return;
                }
            }
        }
    }
}

fn match_trusted_root<'a>(
    path: &Path,
    roots: &'a [(PathBuf, PathBuf)],
) -> Option<(&'a PathBuf, PathBuf)> {
    for (raw_r, canon_r) in roots {
        if let Ok(rel) = path.strip_prefix(canon_r) {
            return Some((canon_r, rel.to_path_buf()));
        }
        if let Ok(rel) = path.strip_prefix(raw_r) {
            return Some((canon_r, rel.to_path_buf()));
        }
    }
    None
}

fn is_excluded_shared_subpath(rel: &Path) -> bool {
    rel.components().any(|c| {
        matches!(
            c.as_os_str().to_str(),
            Some(".cargo-target") | Some("reports")
        )
    })
}

fn sample_dedicated_worktree_shallow(wt_dir: &Path, records: &mut Vec<String>, budget: &mut usize) {
    if *budget == 0 {
        return;
    }
    let Ok(vdir) = VerifiedDir::open_existing(wt_dir) else {
        return;
    };
    let Ok(entries) = try_list_verified_dir_names(&vdir) else {
        return;
    };
    for name in entries {
        if *budget == 0 {
            break;
        }
        if matches!(
            name.as_str(),
            ".git" | ".cargo-target" | "reports" | "node_modules"
        ) {
            continue;
        }
        *budget -= 1;
        if let Ok(st) = stat_entry_nofollow(&vdir, &name)
            && st.exists
        {
            records.push(format!("wt:{name}:{}:{}", st.len, st.mtime_ns));
        }
    }
}

fn probe_repo_locks(
    repo_dir: &Path,
    trusted_root: &Path,
    locks: &mut BTreeSet<String>,
    budget: &mut usize,
) {
    for rel_lock in REPO_LOCK_CANDIDATES {
        if *budget == 0 {
            break;
        }
        *budget -= 1;
        let full = repo_dir.join(rel_lock);
        if let Ok(st) = stat_path_nofollow(&full)
            && st.exists
            && st.is_regular
            && let Ok(display_rel) = full.strip_prefix(trusted_root)
        {
            locks.insert(display_rel.to_string_lossy().to_string());
        }
    }
}

impl WorkspaceObserver for SystemWorkspaceObserver {
    fn observe(
        &self,
        bot_chat_id: &str,
        agent_kind: &str,
        proc_sample: &ProcessTreeSample,
        paths: &ObserverPaths,
    ) -> IoHeartbeatSample {
        let mut budget = MAX_FSTATAT_BUDGET;
        let mut records = Vec::new();
        let mut first_log: Option<PathBuf> = None;

        if agent_kind.eq_ignore_ascii_case("antigravity") {
            collect_agy_session_logs(
                bot_chat_id,
                &paths.orca_app_support_dir,
                &mut records,
                &mut first_log,
                &mut budget,
            );
        } else {
            collect_codex_session_logs(
                proc_sample,
                &paths.codex_sessions_dir,
                &mut records,
                &mut first_log,
                &mut budget,
            );
        }

        let home_canon =
            std::fs::canonicalize(&paths.home_dir).unwrap_or_else(|_| paths.home_dir.clone());
        let roots: Vec<(PathBuf, PathBuf)> = paths
            .trusted_workspace_roots
            .iter()
            .filter_map(|r| {
                let cr = std::fs::canonicalize(r).ok()?;
                (cr.starts_with(&home_canon) && cr != home_canon).then(|| (r.clone(), cr))
            })
            .collect();

        let mut candidate_paths = BTreeSet::new();
        for p in &proc_sample.cwd_paths {
            candidate_paths.insert(p.clone());
        }
        for wf in &proc_sample.writable_files {
            candidate_paths.insert(wf.path.clone());
        }
        if let Some(log_path) = &first_log
            && let Ok(Some(head)) = read_regular_head(log_path, MAX_LOG_HEAD_BYTES)
        {
            extract_paths_from_head(&head, &roots, &mut candidate_paths);
        }

        let mut lock_paths: BTreeSet<String> =
            proc_sample.open_lock_paths.iter().cloned().collect();
        let mut sampled_wts = BTreeSet::new();
        let mut probed_repos = BTreeSet::new();

        for cand in candidate_paths {
            if budget == 0 {
                break;
            }
            let Some((raw_root, rel)) = match_trusted_root(&cand, &roots) else {
                continue;
            };
            if is_excluded_shared_subpath(&rel) {
                continue;
            }
            let comps: Vec<&str> = rel
                .components()
                .filter_map(|c| c.as_os_str().to_str())
                .collect();
            if comps.is_empty() {
                continue;
            }
            let first = comps[0];
            if let Some(main_repo_name) = first.strip_suffix("-worktree") {
                if comps.len() >= 2 {
                    let wt_dir = raw_root.join(first).join(comps[1]);
                    if sampled_wts.insert(wt_dir.clone()) {
                        sample_dedicated_worktree_shallow(&wt_dir, &mut records, &mut budget);
                    }
                    if probed_repos.insert(wt_dir.clone()) {
                        probe_repo_locks(&wt_dir, raw_root, &mut lock_paths, &mut budget);
                    }
                }
                if !main_repo_name.is_empty() {
                    let main_dir = raw_root.join(main_repo_name);
                    if probed_repos.insert(main_dir.clone()) {
                        probe_repo_locks(&main_dir, raw_root, &mut lock_paths, &mut budget);
                    }
                }
            } else {
                let main_dir = raw_root.join(first);
                if probed_repos.insert(main_dir.clone()) {
                    probe_repo_locks(&main_dir, raw_root, &mut lock_paths, &mut budget);
                }
            }
        }

        records.sort();
        let io_fingerprint = if records.is_empty() {
            String::new()
        } else {
            sha256_hex(records.join("\n").as_bytes())
        };
        IoHeartbeatSample {
            io_fingerprint,
            lock_paths: lock_paths.into_iter().collect(),
        }
    }
}
