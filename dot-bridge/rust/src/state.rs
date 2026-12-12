//! Task state persistence and POSIX live-PID lock guards.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::BridgeError;
use crate::config::LOCKED_SUBAGENT_MODEL;
use crate::scanner::ensure_real_dir_chain;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveFileDigest {
    pub len: u64,
    pub fnv1a64: String,
}

#[derive(Debug, Clone)]
pub struct TaskRecord {
    pub task_id: String,
    pub status: String,
    pub created_at_epoch: u64,
    pub deadline_epoch: u64,
    pub updated_at_epoch: u64,
    pub requested_subagent_model: String,
    pub self_reported_only: bool,
    pub workspace_id: String,
    pub issue_uuid: String,
    pub issue_identifier: String,
    pub issue_url: String,
    pub target_comment_id: String,
    pub target_comment_url: String,
    pub project: String,
    pub plan_docs_root: String,
    pub plan_doc_path: String,
    pub plan_doc_filename: String,
    pub worktree_path: String,
    pub expected_branch: String,
    pub baseline_head_sha: String,
    pub base_ref: String,
    pub resolved_base_sha: String,
    pub baseline_comment_ids: Vec<String>,
    pub baseline_doc_slug_ids: Vec<String>,
    pub baseline_doc_uuids: Vec<String>,
    pub baseline_archive_files: BTreeMap<String, ArchiveFileDigest>,
    pub window_id: Option<String>,
    pub matched_comment_id: Option<String>,
    pub matched_doc_slug_id: Option<String>,
    pub matched_doc_uuid: Option<String>,
    pub matched_archive_file: Option<String>,
    pub dot_reply_excerpt: Option<String>,
    pub blocked_reason: Option<String>,
    pub round_commits: Vec<Value>,
    pub round_diff_stat: Option<String>,
    pub base_diff_stat: Option<String>,
    pub archive_missing_polls: u32,
}

fn req_str(obj: &Map<String, Value>, key: &str) -> Result<String, BridgeError> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .ok_or_else(|| {
            BridgeError::new("STATE_CORRUPT", 1, format!("missing string field '{key}'"))
        })
}

fn opt_str(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

fn str_vec(obj: &Map<String, Value>, key: &str) -> Vec<String> {
    obj.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

impl TaskRecord {
    pub fn to_json(&self) -> Value {
        let mut arch = Map::new();
        for (k, d) in &self.baseline_archive_files {
            arch.insert(k.clone(), json!({ "len": d.len, "fnv1a64": d.fnv1a64 }));
        }
        json!({
            "task_id": self.task_id,
            "status": self.status,
            "created_at_epoch": self.created_at_epoch,
            "deadline_epoch": self.deadline_epoch,
            "updated_at_epoch": self.updated_at_epoch,
            "requested_subagent_model": self.requested_subagent_model,
            "self_reported_only": self.self_reported_only,
            "workspace_id": self.workspace_id,
            "issue_uuid": self.issue_uuid,
            "issue_identifier": self.issue_identifier,
            "issue_url": self.issue_url,
            "target_comment_id": self.target_comment_id,
            "target_comment_url": self.target_comment_url,
            "project": self.project,
            "plan_docs_root": self.plan_docs_root,
            "plan_doc_path": self.plan_doc_path,
            "plan_doc_filename": self.plan_doc_filename,
            "worktree_path": self.worktree_path,
            "expected_branch": self.expected_branch,
            "baseline_head_sha": self.baseline_head_sha,
            "base_ref": self.base_ref,
            "resolved_base_sha": self.resolved_base_sha,
            "baseline_comment_ids": self.baseline_comment_ids,
            "baseline_doc_slug_ids": self.baseline_doc_slug_ids,
            "baseline_doc_uuids": self.baseline_doc_uuids,
            "baseline_archive_files": Value::Object(arch),
            "window_id": self.window_id,
            "matched_comment_id": self.matched_comment_id,
            "matched_doc_slug_id": self.matched_doc_slug_id,
            "matched_doc_uuid": self.matched_doc_uuid,
            "matched_archive_file": self.matched_archive_file,
            "dot_reply_excerpt": self.dot_reply_excerpt,
            "blocked_reason": self.blocked_reason,
            "round_commits": self.round_commits,
            "round_diff_stat": self.round_diff_stat,
            "base_diff_stat": self.base_diff_stat,
            "archive_missing_polls": self.archive_missing_polls,
        })
    }

    pub fn from_json(val: &Value) -> Result<Self, BridgeError> {
        let Some(obj) = val.as_object() else {
            return Err(BridgeError::new(
                "STATE_CORRUPT",
                1,
                "task record must be a JSON object",
            ));
        };
        let mut baseline_archive_files = BTreeMap::new();
        if let Some(arch) = obj.get("baseline_archive_files").and_then(Value::as_object) {
            for (name, entry) in arch {
                if let Some(eobj) = entry.as_object() {
                    let len = eobj.get("len").and_then(Value::as_u64).unwrap_or(0);
                    let fnv = eobj
                        .get("fnv1a64")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    baseline_archive_files
                        .insert(name.clone(), ArchiveFileDigest { len, fnv1a64: fnv });
                }
            }
        }
        Ok(Self {
            task_id: req_str(obj, "task_id")?,
            status: req_str(obj, "status")?,
            created_at_epoch: obj
                .get("created_at_epoch")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            deadline_epoch: obj
                .get("deadline_epoch")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            updated_at_epoch: obj
                .get("updated_at_epoch")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            requested_subagent_model: opt_str(obj, "requested_subagent_model")
                .unwrap_or_else(|| LOCKED_SUBAGENT_MODEL.to_string()),
            self_reported_only: obj
                .get("self_reported_only")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            workspace_id: req_str(obj, "workspace_id")?,
            issue_uuid: req_str(obj, "issue_uuid")?,
            issue_identifier: req_str(obj, "issue_identifier")?,
            issue_url: req_str(obj, "issue_url")?,
            target_comment_id: req_str(obj, "target_comment_id")?,
            target_comment_url: req_str(obj, "target_comment_url")?,
            project: req_str(obj, "project")?,
            plan_docs_root: req_str(obj, "plan_docs_root")?,
            plan_doc_path: req_str(obj, "plan_doc_path")?,
            plan_doc_filename: req_str(obj, "plan_doc_filename")?,
            worktree_path: req_str(obj, "worktree_path")?,
            expected_branch: req_str(obj, "expected_branch")?,
            baseline_head_sha: req_str(obj, "baseline_head_sha")?,
            base_ref: opt_str(obj, "base_ref").unwrap_or_else(|| "main".to_string()),
            resolved_base_sha: req_str(obj, "resolved_base_sha")?,
            baseline_comment_ids: str_vec(obj, "baseline_comment_ids"),
            baseline_doc_slug_ids: str_vec(obj, "baseline_doc_slug_ids"),
            baseline_doc_uuids: str_vec(obj, "baseline_doc_uuids"),
            baseline_archive_files,
            window_id: opt_str(obj, "window_id"),
            matched_comment_id: opt_str(obj, "matched_comment_id"),
            matched_doc_slug_id: opt_str(obj, "matched_doc_slug_id"),
            matched_doc_uuid: opt_str(obj, "matched_doc_uuid"),
            matched_archive_file: opt_str(obj, "matched_archive_file"),
            dot_reply_excerpt: opt_str(obj, "dot_reply_excerpt"),
            blocked_reason: opt_str(obj, "blocked_reason"),
            round_commits: obj
                .get("round_commits")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            round_diff_stat: opt_str(obj, "round_diff_stat"),
            base_diff_stat: opt_str(obj, "base_diff_stat"),
            archive_missing_polls: obj
                .get("archive_missing_polls")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0),
        })
    }
}

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

#[cfg(unix)]
pub fn is_pid_alive(pid: u32) -> bool {
    let Ok(pid_i32) = i32::try_from(pid) else {
        return false;
    };
    if pid_i32 <= 0 {
        return false;
    }
    // SAFETY: POSIX `kill(pid, 0)` performs existence/permission check without delivering a signal.
    let rc = unsafe { kill(pid_i32, 0) };
    if rc == 0 {
        return true;
    }
    let err = std::io::Error::last_os_error();
    matches!(err.raw_os_error(), Some(code) if code == 1) // EPERM means process exists under another user
}

#[cfg(not(unix))]
pub fn is_pid_alive(pid: u32) -> bool {
    pid == std::process::id()
}

fn parse_lock_pid(content: &str) -> Option<u32> {
    for line in content.lines() {
        if let Some(rest) = line.trim().strip_prefix("pid=")
            && let Ok(pid) = rest.trim().parse::<u32>()
        {
            return Some(pid);
        }
    }
    content.trim().parse::<u32>().ok()
}

#[derive(Debug)]
pub struct PidLockGuard {
    path: PathBuf,
    owner_pid: u32,
}

impl PidLockGuard {
    pub fn acquire(
        state_dir: &Path,
        lock_path: &Path,
        busy_code: &'static str,
    ) -> Result<Self, BridgeError> {
        let parent = lock_path.parent().unwrap_or(state_dir);
        ensure_real_dir_chain(state_dir, parent)?;

        let my_pid = std::process::id();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        for attempt in 0..2 {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(lock_path) {
                Ok(mut f) => {
                    let _ = writeln!(f, "pid={my_pid}\ncreated={now}");
                    let _ = f.sync_all();
                    return Ok(Self {
                        path: lock_path.to_path_buf(),
                        owner_pid: my_pid,
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let meta = fs::symlink_metadata(lock_path).map_err(|me| {
                        BridgeError::new(busy_code, 4, format!("cannot inspect lock file: {me}"))
                    })?;
                    if meta.file_type().is_symlink() {
                        return Err(BridgeError::new(
                            "SYMLINK_REJECTED",
                            1,
                            "lock path is a symlink",
                        ));
                    }
                    let existing = fs::read_to_string(lock_path).unwrap_or_default();
                    if let Some(pid) = parse_lock_pid(&existing) {
                        if is_pid_alive(pid) {
                            return Err(BridgeError::new(
                                busy_code,
                                4,
                                format!("lock '{}' held by live PID {pid}", lock_path.display()),
                            ));
                        }
                        if attempt == 0 {
                            let _ = fs::remove_file(lock_path);
                            continue;
                        }
                    }
                    return Err(BridgeError::new(
                        busy_code,
                        4,
                        format!("lock '{}' is currently held", lock_path.display()),
                    ));
                }
                Err(e) => {
                    return Err(BridgeError::new(
                        "LOCK_IO_ERROR",
                        4,
                        format!("failed acquiring lock '{}': {e}", lock_path.display()),
                    ));
                }
            }
        }
        Err(BridgeError::new(
            busy_code,
            4,
            format!("lock '{}' busy", lock_path.display()),
        ))
    }
}

impl Drop for PidLockGuard {
    fn drop(&mut self) {
        if let Ok(content) = fs::read_to_string(&self.path)
            && parse_lock_pid(&content) == Some(self.owner_pid)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub fn validate_task_id(task_id: &str) -> Result<(), BridgeError> {
    if task_id.is_empty()
        || task_id.len() > 80
        || !task_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(BridgeError::new(
            "INVALID_TASK_ID",
            2,
            format!("invalid task_id '{task_id}'"),
        ));
    }
    Ok(())
}

pub fn save_task_record(state_dir: &Path, record: &TaskRecord) -> Result<PathBuf, BridgeError> {
    validate_task_id(&record.task_id)?;
    let tasks_dir = state_dir.join("tasks");
    ensure_real_dir_chain(state_dir, &tasks_dir)?;
    let target = tasks_dir.join(format!("{}.json", record.task_id));
    if let Ok(meta) = fs::symlink_metadata(&target)
        && meta.file_type().is_symlink()
    {
        return Err(BridgeError::new(
            "SYMLINK_REJECTED",
            1,
            "task state file is a symlink",
        ));
    }
    let tmp = tasks_dir.join(format!(".{}.{}.tmp", record.task_id, std::process::id()));
    let body = serde_json::to_string_pretty(&record.to_json()).map_err(|e| {
        BridgeError::new(
            "STATE_WRITE_ERROR",
            1,
            format!("failed serializing task record: {e}"),
        )
    })?;
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)
        .map_err(|e| {
            BridgeError::new(
                "STATE_WRITE_ERROR",
                1,
                format!("failed writing temp state: {e}"),
            )
        })?;
    f.write_all(body.as_bytes())
        .and_then(|_| f.sync_all())
        .map_err(|e| {
            let _ = fs::remove_file(&tmp);
            BridgeError::new(
                "STATE_WRITE_ERROR",
                1,
                format!("failed flushing state: {e}"),
            )
        })?;
    fs::rename(&tmp, &target).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        BridgeError::new(
            "STATE_WRITE_ERROR",
            1,
            format!("failed renaming state: {e}"),
        )
    })?;
    Ok(target)
}

pub fn load_task_record(state_dir: &Path, task_id: &str) -> Result<TaskRecord, BridgeError> {
    validate_task_id(task_id)?;
    let target = state_dir.join("tasks").join(format!("{task_id}.json"));
    if let Ok(meta) = fs::symlink_metadata(&target)
        && meta.file_type().is_symlink()
    {
        return Err(BridgeError::new(
            "SYMLINK_REJECTED",
            1,
            "task state file is a symlink",
        ));
    }
    let raw = fs::read_to_string(&target).map_err(|e| {
        BridgeError::new(
            "TASK_NOT_FOUND",
            2,
            format!("failed reading task '{task_id}': {e}"),
        )
    })?;
    let val: Value = serde_json::from_str(&raw).map_err(|e| {
        BridgeError::new("STATE_CORRUPT", 1, format!("invalid task state JSON: {e}"))
    })?;
    TaskRecord::from_json(&val)
}
