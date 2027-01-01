//! Relay persistent storage, stable fine-grained locks, exact-mode readonly snapshots, and GC.

use crate::fs_guard::{
    FlockGuard, VerifiedDir, cstr_from_bytes, current_euid, fstat_fd, open_dir_step,
    read_regular_owned_private_in_dir, try_list_verified_dir_names, unlink_if_exists,
    verify_strictly_under_home, write_private_atomic,
};
use crate::relay_model::{
    MAX_MONITOR_TTL_SECS, MAX_RELAY_JSON_BYTES, MIN_MONITOR_TTL_SECS, RELAY_SCHEMA_VERSION,
    RELAY_TERMINAL_GC_TTL_MS, RelayFileStamp, RelayRecord, RelayStamp, RelayStatus,
    normalize_session_uuid, validate_bot_or_role, validate_chain_instance_id, validate_issue_id,
    validate_relay_id,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const CLEANUP_LOCK_NAME: &str = "cleanup.lock";
const MAX_MARKER_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelaySnapshot {
    Authoritative {
        records: Vec<RelayRecord>,
        stamp: RelayStamp,
    },
    Unavailable(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupStage {
    RunOutcomeUnknown,
    AbortedNotRunPendingRemove,
    DispatchedPendingRemove,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationCleanupMarker {
    pub automation_id: String,
    pub relay_id: String,
    pub chain_instance_id: String,
    pub hop_seq: u32,
    pub stage: CleanupStage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayStoreError {
    pub exit_code: i32,
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GcTerminalReport {
    pub checked: usize,
    pub removed: usize,
    pub skipped_busy: usize,
}

pub struct RelayStore {
    home_dir: PathBuf,
    root_dir: VerifiedDir,
    locks_dir: VerifiedDir,
    target_locks_dir: VerifiedDir,
    relays_dir: VerifiedDir,
    cleanup_dir: VerifiedDir,
}

pub trait RelayRecordWriter {
    fn write_relay(&self, store: &RelayStore, rec: &RelayRecord) -> Result<(), String>;
    fn delete_relay(&self, store: &RelayStore, relay_id: &str) -> Result<(), String>;
}

#[derive(Debug, Clone, Default)]
pub struct DiskRelayRecordWriter;

impl RelayRecordWriter for DiskRelayRecordWriter {
    fn write_relay(&self, store: &RelayStore, rec: &RelayRecord) -> Result<(), String> {
        store.write_relay(rec)
    }

    fn delete_relay(&self, store: &RelayStore, relay_id: &str) -> Result<(), String> {
        store.delete_relay_file(relay_id)
    }
}

pub(crate) fn validate_automation_id(id: &str) -> bool {
    let b = id.as_bytes();
    !b.is_empty()
        && b.len() <= 128
        && b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

pub(crate) fn validate_relay_record_for_file(
    rec: &RelayRecord,
    expected_relay_id: &str,
) -> Result<(), &'static str> {
    if rec.schema_version != RELAY_SCHEMA_VERSION {
        return Err("relay_schema_mismatch");
    }
    validate_relay_id(&rec.relay_id).map_err(|_| "relay_id_invalid")?;
    if rec.relay_id != expected_relay_id {
        return Err("relay_id_mismatch");
    }
    validate_chain_instance_id(&rec.chain_instance_id).map_err(|_| "relay_invalid_instance_id")?;
    validate_issue_id(&rec.issue).map_err(|_| "relay_invalid_issue")?;
    let norm_root = normalize_session_uuid(&rec.root_coordinator_session_id)
        .map_err(|_| "relay_invalid_root")?;
    if norm_root != rec.root_coordinator_session_id {
        return Err("relay_invalid_root");
    }
    if !(MIN_MONITOR_TTL_SECS..=MAX_MONITOR_TTL_SECS).contains(&rec.monitor_ttl_secs) {
        return Err("relay_invalid_ttl");
    }
    match rec.status {
        RelayStatus::Initializing => {
            if rec.active_hop_seq != 0 {
                return Err("relay_invalid_hop_seq");
            }
        }
        RelayStatus::Active | RelayStatus::Completed | RelayStatus::PausedNeedsHuman => {
            if rec.active_hop_seq == 0 {
                return Err("relay_invalid_hop_seq");
            }
        }
        RelayStatus::Cleared => {}
    }
    if rec.active_hop_seq > 0 {
        validate_bot_or_role(&rec.active_bot).map_err(|_| "relay_invalid_active_bot")?;
        let norm_chat =
            normalize_session_uuid(&rec.active_chat_id).map_err(|_| "relay_invalid_active_chat")?;
        if norm_chat != rec.active_chat_id {
            return Err("relay_invalid_active_chat");
        }
    }
    Ok(())
}

pub(crate) fn check_exact_private_dir_mode(dir: &VerifiedDir) -> Result<(), &'static str> {
    let st = fstat_fd(dir.as_raw_fd()).map_err(|_| "relay_dir_fstat_failed")?;
    if st.st_uid != current_euid() {
        return Err("relay_dir_owner_mismatch");
    }
    if (st.st_mode & 0o7777) != 0o700 {
        return Err("relay_dir_insecure_mode");
    }
    Ok(())
}

pub(crate) fn open_existing_exact_child_dir(
    parent: &VerifiedDir,
    child_name: &str,
) -> Result<Option<VerifiedDir>, &'static str> {
    let cname = cstr_from_bytes(child_name.as_bytes()).map_err(|_| "invalid_path")?;
    let fd = match open_dir_step(parent.as_raw_fd(), &cname) {
        Ok(fd) => fd,
        Err(e) if e == libc::ENOENT => return Ok(None),
        Err(e) if e == libc::ELOOP || e == libc::ENOTDIR => {
            return Err("relay_dir_symlink_or_not_dir");
        }
        Err(_) => return Err("relay_dir_open_failed"),
    };
    let dir = VerifiedDir::from_owned_fd(fd);
    check_exact_private_dir_mode(&dir)?;
    Ok(Some(dir))
}

/// Strictly read-only, zero-side-effect snapshot of `relay_state_dir/relays/*.json`.
/// Never creates directories, never calls `fchmod`, never acquires or creates `.lock` files.
pub fn read_relay_snapshot_readonly(relay_state_dir: &Path) -> RelaySnapshot {
    let root_dir = match VerifiedDir::open_existing_private(relay_state_dir) {
        Ok(d) => d,
        Err("not_found") => {
            return RelaySnapshot::Authoritative {
                records: Vec::new(),
                stamp: RelayStamp {
                    dir_exists: false,
                    files: Vec::new(),
                },
            };
        }
        Err("state_dir_insecure_mode") => {
            return RelaySnapshot::Unavailable("relay_dir_insecure_mode");
        }
        Err("owner_mismatch") => return RelaySnapshot::Unavailable("relay_dir_owner_mismatch"),
        Err("symlink_or_not_dir") => {
            return RelaySnapshot::Unavailable("relay_dir_symlink_or_not_dir");
        }
        Err(code) => return RelaySnapshot::Unavailable(code),
    };
    if let Err(code) = check_exact_private_dir_mode(&root_dir) {
        return RelaySnapshot::Unavailable(code);
    }
    let relays_dir = match open_existing_exact_child_dir(&root_dir, "relays") {
        Ok(Some(d)) => d,
        Ok(None) => {
            return RelaySnapshot::Authoritative {
                records: Vec::new(),
                stamp: RelayStamp {
                    dir_exists: false,
                    files: Vec::new(),
                },
            };
        }
        Err(code) => return RelaySnapshot::Unavailable(code),
    };
    let Ok(names) = try_list_verified_dir_names(&relays_dir) else {
        return RelaySnapshot::Unavailable("relay_dir_list_failed");
    };
    let mut records = Vec::new();
    let mut files = Vec::new();
    for name in names {
        let Some(expected_id) = name.strip_suffix(".json") else {
            continue;
        };
        if validate_relay_id(expected_id).is_err() {
            return RelaySnapshot::Unavailable("relay_invalid_filename");
        }
        let (bytes, st) =
            match read_regular_owned_private_in_dir(&relays_dir, &name, MAX_RELAY_JSON_BYTES) {
                Ok(Some(pair)) => pair,
                Ok(None) => continue,
                Err(code) => return RelaySnapshot::Unavailable(code),
            };
        let Ok(rec) = serde_json::from_slice::<RelayRecord>(&bytes) else {
            return RelaySnapshot::Unavailable("relay_json_corrupt");
        };
        if let Err(code) = validate_relay_record_for_file(&rec, expected_id) {
            return RelaySnapshot::Unavailable(code);
        }
        files.push(RelayFileStamp {
            name,
            len: st.len,
            mtime_ns: st.mtime_ns,
            ino: st.ino,
        });
        records.push(rec);
    }
    files.sort_by(|a, b| a.name.cmp(&b.name));
    RelaySnapshot::Authoritative {
        records,
        stamp: RelayStamp {
            dir_exists: true,
            files,
        },
    }
}

pub fn read_cleanup_markers_readonly(relay_state_dir: &Path) -> Vec<AutomationCleanupMarker> {
    let Ok(root) = VerifiedDir::open_existing_private(relay_state_dir) else {
        return Vec::new();
    };
    if check_exact_private_dir_mode(&root).is_err() {
        return Vec::new();
    }
    let Ok(Some(cdir)) = open_existing_exact_child_dir(&root, "automation_cleanup") else {
        return Vec::new();
    };
    let Ok(names) = try_list_verified_dir_names(&cdir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for name in names {
        if !name.ends_with(".json") {
            continue;
        }
        if let Ok(Some((bytes, _))) =
            read_regular_owned_private_in_dir(&cdir, &name, MAX_MARKER_BYTES)
            && let Ok(m) = serde_json::from_slice::<AutomationCleanupMarker>(&bytes)
        {
            out.push(m);
        }
    }
    out
}

impl RelayStore {
    pub fn open_writable(relay_state_dir: &Path, home_dir: &Path) -> Result<Self, RelayStoreError> {
        if !verify_strictly_under_home(relay_state_dir, home_dir) {
            return Err(RelayStoreError {
                exit_code: 2,
                code: "invalid_state_dir",
                message: "relay state dir must be a clean path strictly under $HOME".to_string(),
            });
        }
        let root =
            VerifiedDir::ensure_private_dir(relay_state_dir).map_err(|e| RelayStoreError {
                exit_code: 3,
                code: "state_dir_unsafe",
                message: e,
            })?;
        check_exact_private_dir_mode(&root).map_err(|code| RelayStoreError {
            exit_code: 3,
            code,
            message: format!("relay state dir mode check failed: {code}"),
        })?;
        let locks_dir =
            root.open_or_create_private_child("locks")
                .map_err(|e| RelayStoreError {
                    exit_code: 3,
                    code: "state_dir_unsafe",
                    message: e,
                })?;
        let target_locks_dir = root
            .open_or_create_private_child("target_locks")
            .map_err(|e| RelayStoreError {
                exit_code: 3,
                code: "state_dir_unsafe",
                message: e,
            })?;
        let relays_dir =
            root.open_or_create_private_child("relays")
                .map_err(|e| RelayStoreError {
                    exit_code: 3,
                    code: "state_dir_unsafe",
                    message: e,
                })?;
        let cleanup_dir = root
            .open_or_create_private_child("automation_cleanup")
            .map_err(|e| RelayStoreError {
                exit_code: 3,
                code: "state_dir_unsafe",
                message: e,
            })?;
        Ok(Self {
            home_dir: home_dir.to_path_buf(),
            root_dir: root,
            locks_dir,
            target_locks_dir,
            relays_dir,
            cleanup_dir,
        })
    }

    pub(crate) fn staging_root(&self) -> PathBuf {
        if let Ok(raw) = std::env::var("ORCA_WORKFLOW_STAGING_ROOT")
            && crate::fs_guard::validate_clean_abs_path(&raw).is_ok()
        {
            return PathBuf::from(raw);
        }
        self.home_dir.join(".cache/orca-workflow")
    }

    pub(crate) fn list_relay_file_names(&self) -> Result<Vec<String>, String> {
        try_list_verified_dir_names(&self.relays_dir)
    }

    pub(crate) fn open_history_dir(&self) -> Result<VerifiedDir, String> {
        let dir = self.root_dir.open_or_create_private_child("history")?;
        check_exact_private_dir_mode(&dir).map_err(|code| format!("history_dir_mode:{code}"))?;
        Ok(dir)
    }

    pub(crate) fn open_existing_history_dir(&self) -> Result<Option<VerifiedDir>, &'static str> {
        open_existing_exact_child_dir(&self.root_dir, "history")
    }

    pub fn acquire_relay_lock(
        &self,
        relay_id: &str,
        timeout_ms: u64,
    ) -> Result<Option<FlockGuard>, &'static str> {
        validate_relay_id(relay_id)?;
        FlockGuard::acquire_exclusive_blocking(
            &self.locks_dir,
            &format!("{relay_id}.lock"),
            timeout_ms,
        )
    }

    pub fn try_acquire_relay_lock(
        &self,
        relay_id: &str,
    ) -> Result<Option<FlockGuard>, &'static str> {
        self.acquire_relay_lock(relay_id, 0)
    }

    /// Acquires `target_locks/<lowercase_uuid>.lock`.
    /// Strict lock-order invariant: always acquire chain `locks/<relay_id>.lock` BEFORE
    /// `target_locks/<uuid>.lock`, never in reverse. Never unlink lock files.
    pub fn acquire_target_chat_lock(
        &self,
        target_uuid: &str,
        timeout_ms: u64,
    ) -> Result<Option<FlockGuard>, &'static str> {
        let norm = normalize_session_uuid(target_uuid)?;
        FlockGuard::acquire_exclusive_blocking(
            &self.target_locks_dir,
            &format!("{norm}.lock"),
            timeout_ms,
        )
    }

    pub fn try_acquire_target_chat_lock(
        &self,
        target_uuid: &str,
    ) -> Result<Option<FlockGuard>, &'static str> {
        self.acquire_target_chat_lock(target_uuid, 0)
    }

    pub fn acquire_cleanup_lock(
        &self,
        timeout_ms: u64,
    ) -> Result<Option<FlockGuard>, &'static str> {
        FlockGuard::acquire_exclusive_blocking(&self.cleanup_dir, CLEANUP_LOCK_NAME, timeout_ms)
    }

    pub fn try_acquire_cleanup_lock(&self) -> Result<Option<FlockGuard>, &'static str> {
        self.acquire_cleanup_lock(0)
    }

    pub fn read_relay(&self, relay_id: &str) -> Result<Option<RelayRecord>, &'static str> {
        validate_relay_id(relay_id)?;
        let fname = format!("{relay_id}.json");
        let Some((bytes, _)) =
            read_regular_owned_private_in_dir(&self.relays_dir, &fname, MAX_RELAY_JSON_BYTES)?
        else {
            return Ok(None);
        };
        let rec: RelayRecord = serde_json::from_slice(&bytes).map_err(|_| "relay_json_corrupt")?;
        validate_relay_record_for_file(&rec, relay_id)?;
        Ok(Some(rec))
    }

    pub fn write_relay(&self, rec: &RelayRecord) -> Result<(), String> {
        validate_relay_id(&rec.relay_id).map_err(str::to_string)?;
        let bytes = serde_json::to_vec_pretty(rec).map_err(|e| format!("serialize_failed:{e}"))?;
        if bytes.len() > MAX_RELAY_JSON_BYTES {
            return Err("relay_record_too_large".to_string());
        }
        write_private_atomic(&self.relays_dir, &format!("{}.json", rec.relay_id), &bytes)
    }

    /// Removes ONLY `relays/<relay_id>.json`; NEVER unlinks `locks/<relay_id>.lock`.
    pub fn delete_relay_file(&self, relay_id: &str) -> Result<(), String> {
        validate_relay_id(relay_id).map_err(str::to_string)?;
        unlink_if_exists(&self.relays_dir, &format!("{relay_id}.json"))
    }

    pub fn list_relay_records_strict(&self) -> Result<Vec<RelayRecord>, &'static str> {
        let names =
            try_list_verified_dir_names(&self.relays_dir).map_err(|_| "relay_dir_list_failed")?;
        let mut out = Vec::new();
        for name in names {
            let Some(id) = name.strip_suffix(".json") else {
                continue;
            };
            validate_relay_id(id).map_err(|_| "relay_invalid_filename")?;
            if let Some(rec) = self.read_relay(id)? {
                out.push(rec);
            }
        }
        Ok(out)
    }

    pub fn write_cleanup_marker(&self, marker: &AutomationCleanupMarker) -> Result<(), String> {
        if !validate_automation_id(&marker.automation_id) {
            return Err("invalid_automation_id".to_string());
        }
        let bytes =
            serde_json::to_vec_pretty(marker).map_err(|e| format!("serialize_failed:{e}"))?;
        write_private_atomic(
            &self.cleanup_dir,
            &format!("{}.json", marker.automation_id),
            &bytes,
        )
    }

    pub fn read_cleanup_marker(
        &self,
        file_name: &str,
    ) -> Result<Option<AutomationCleanupMarker>, &'static str> {
        let Some((bytes, _)) =
            read_regular_owned_private_in_dir(&self.cleanup_dir, file_name, MAX_MARKER_BYTES)?
        else {
            return Ok(None);
        };
        let marker: AutomationCleanupMarker =
            serde_json::from_slice(&bytes).map_err(|_| "marker_json_corrupt")?;
        if !validate_automation_id(&marker.automation_id) {
            return Err("invalid_automation_id");
        }
        Ok(Some(marker))
    }

    pub fn delete_cleanup_marker(&self, automation_id: &str) -> Result<(), String> {
        if !validate_automation_id(automation_id) {
            return Err("invalid_automation_id".to_string());
        }
        unlink_if_exists(&self.cleanup_dir, &format!("{automation_id}.json"))
    }

    pub fn list_cleanup_marker_names(&self) -> Result<Vec<String>, String> {
        let names = try_list_verified_dir_names(&self.cleanup_dir)?;
        Ok(names.into_iter().filter(|n| n.ends_with(".json")).collect())
    }

    /// Re-verifies each terminal relay record under non-blocking per-relay lock before unlinking.
    /// Never unlinks `locks/<relay_id>.lock`.
    pub fn gc_terminal_relays(&self, now_ms: u64) -> GcTerminalReport {
        let mut rep = GcTerminalReport::default();
        let Ok(names) = try_list_verified_dir_names(&self.relays_dir) else {
            return rep;
        };
        for name in names {
            let Some(relay_id) = name.strip_suffix(".json") else {
                continue;
            };
            if validate_relay_id(relay_id).is_err() {
                continue;
            }
            rep.checked += 1;
            let guard = match self.try_acquire_relay_lock(relay_id) {
                Ok(Some(g)) => g,
                Ok(None) => {
                    rep.skipped_busy += 1;
                    continue;
                }
                Err(_) => continue,
            };
            if let Ok(Some(rec)) = self.read_relay(relay_id)
                && rec.pending_op.is_none()
                && matches!(
                    rec.status,
                    RelayStatus::Completed | RelayStatus::PausedNeedsHuman | RelayStatus::Cleared
                )
                && now_ms.saturating_sub(rec.updated_at_ms) > RELAY_TERMINAL_GC_TTL_MS
                && crate::relay_history::sync_relay_history_under_lock(
                    self,
                    &rec,
                    crate::relay_history::HistorySyncKind::Recovery,
                    now_ms,
                )
                .is_ok()
                && self.delete_relay_file(relay_id).is_ok()
            {
                rep.removed += 1;
            }
            drop(guard);
        }
        rep
    }
}
