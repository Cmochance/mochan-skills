//! L2 fail-closed state persistence, Orca DB stat fingerprinting, and 24h/200-entry GC.

use crate::fs_guard::{
    VerifiedDir, read_regular_owned_in_dir, stat_path_nofollow, write_private_atomic,
};
use crate::model::{
    DbFileStamp, DeliveryRecord, OrcaDbStamp, STATE_SCHEMA_VERSION, WatchdogState, make_turn_key,
};
use std::collections::BTreeSet;
use std::path::Path;

pub const STATE_FILE_NAME: &str = "watchdog_state.json";
pub const LOCK_FILE_NAME: &str = "watchdog.lock";
const MAX_STATE_BYTES: usize = 4 * 1024 * 1024;
const HISTORY_TTL_MS: u64 = 86_400_000;
const MAX_INACTIVE_DELIVERIES: usize = 200;
const MAX_CHAT_BOT_CACHE: usize = 512;

const DB_FILES: [&str; 4] = [
    "orchestration.db",
    "orchestration.db-wal",
    "bot-items.sqlite",
    "bot-items.sqlite-wal",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateError {
    pub code: &'static str,
    pub message: String,
}

impl StateError {
    pub fn new(code: &'static str, msg: impl Into<String>) -> Self {
        Self {
            code,
            message: msg.into(),
        }
    }
}

pub trait StatePersistence {
    fn save_state(&self, dir: &VerifiedDir, state: &WatchdogState) -> Result<(), StateError>;
}

#[derive(Debug, Clone, Default)]
pub struct DiskStatePersistence;

impl StatePersistence for DiskStatePersistence {
    fn save_state(&self, dir: &VerifiedDir, state: &WatchdogState) -> Result<(), StateError> {
        save_state_atomic(dir, state)
    }
}

fn parse_state_bytes(bytes: &[u8]) -> Result<WatchdogState, StateError> {
    let state: WatchdogState = serde_json::from_slice(bytes)
        .map_err(|e| StateError::new("state_corrupt", format!("invalid state JSON: {e}")))?;
    if state.schema_version != STATE_SCHEMA_VERSION {
        return Err(StateError::new(
            "state_schema_mismatch",
            format!("unsupported schema_version: {}", state.schema_version),
        ));
    }
    Ok(state)
}

#[cfg(unix)]
pub fn load_state_readonly(state_dir: &Path) -> Result<Option<WatchdogState>, StateError> {
    let dir = match VerifiedDir::open_existing_private(state_dir) {
        Ok(d) => d,
        Err("not_found") => return Ok(None),
        Err(code) => return Err(StateError::new("state_dir_unsafe", code)),
    };
    let Some(bytes) = read_regular_owned_in_dir(&dir, STATE_FILE_NAME, MAX_STATE_BYTES)
        .map_err(|code| StateError::new("state_file_unsafe", code))?
    else {
        return Ok(None);
    };
    parse_state_bytes(&bytes).map(Some)
}

#[cfg(not(unix))]
pub fn load_state_readonly(_state_dir: &Path) -> Result<Option<WatchdogState>, StateError> {
    Err(StateError::new("unsupported_platform", "unix required"))
}

#[cfg(unix)]
pub fn load_state_in_dir(dir: &VerifiedDir) -> Result<WatchdogState, StateError> {
    let Some(bytes) = read_regular_owned_in_dir(dir, STATE_FILE_NAME, MAX_STATE_BYTES)
        .map_err(|code| StateError::new("state_file_unsafe", code))?
    else {
        return Ok(WatchdogState::new());
    };
    parse_state_bytes(&bytes)
}

#[cfg(not(unix))]
pub fn load_state_in_dir(_dir: &VerifiedDir) -> Result<WatchdogState, StateError> {
    Err(StateError::new("unsupported_platform", "unix required"))
}

#[cfg(unix)]
pub fn save_state_atomic(dir: &VerifiedDir, state: &WatchdogState) -> Result<(), StateError> {
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|e| StateError::new("state_serialize_failed", format!("{e}")))?;
    write_private_atomic(dir, STATE_FILE_NAME, &bytes)
        .map_err(|e| StateError::new("state_write_failed", e))
}

#[cfg(not(unix))]
pub fn save_state_atomic(_dir: &VerifiedDir, _state: &WatchdogState) -> Result<(), StateError> {
    Err(StateError::new("unsupported_platform", "unix required"))
}

/// Read-only `stat` check of `orcad.lock` and the 4 Orca SQLite files.
#[cfg(unix)]
pub fn sample_orca_db_stamp(orca_app_support_dir: &Path) -> (bool, OrcaDbStamp) {
    let lock_exists = stat_path_nofollow(&orca_app_support_dir.join("orcad.lock"))
        .map(|s| s.exists)
        .unwrap_or(false);
    let mut files = std::array::from_fn(|_| DbFileStamp::default());
    for (idx, name) in DB_FILES.iter().enumerate() {
        if let Ok(st) = stat_path_nofollow(&orca_app_support_dir.join(name)) {
            files[idx] = DbFileStamp {
                exists: st.exists,
                len: st.len,
                mtime_ns: st.mtime_ns,
            };
        }
    }
    (lock_exists, OrcaDbStamp { files })
}

#[cfg(not(unix))]
pub fn sample_orca_db_stamp(_orca_app_support_dir: &Path) -> (bool, OrcaDbStamp) {
    (false, OrcaDbStamp::default())
}

fn event_key_prefix(event_key: &str) -> Option<&str> {
    let last_colon = event_key.rfind(':')?;
    Some(&event_key[..last_colon])
}

/// Garbage-collects inactive delivery records older than 24h (and caps inactive history at 200).
/// NEVER evicts any delivery record that is `InFlight`, whose `(bot_chat_id, turn_at_ms)` is
/// active in `tracked_turns`, or whose settled watch still has `active_condition == true`.
pub fn gc_state(state: &mut WatchdogState, now_ms: u64) {
    let active_turns: BTreeSet<String> = state
        .tracked_turns
        .values()
        .map(|t| make_turn_key(&t.chat_id, t.turn_at_ms))
        .collect();

    let mut inactive: Vec<(String, u64)> = Vec::new();
    let mut to_remove: Vec<String> = Vec::new();

    for (key, rec) in &state.deliveries {
        let is_active = rec.is_inflight()
            || event_key_prefix(key).is_some_and(|p| active_turns.contains(p))
            || state
                .settled_watches
                .get(key)
                .is_some_and(|w| w.active_condition);
        if is_active {
            continue;
        }
        let age = now_ms.saturating_sub(rec.updated_at_ms());
        if age > HISTORY_TTL_MS {
            to_remove.push(key.clone());
        } else {
            inactive.push((key.clone(), rec.updated_at_ms()));
        }
    }

    if inactive.len() > MAX_INACTIVE_DELIVERIES {
        inactive.sort_by_key(|entry| std::cmp::Reverse(entry.1));
        for (k, _) in inactive.into_iter().skip(MAX_INACTIVE_DELIVERIES) {
            to_remove.push(k);
        }
    }

    for k in to_remove {
        state.deliveries.remove(&k);
    }

    state.settled_watches.retain(|key, w| {
        w.active_condition
            || state
                .deliveries
                .get(key)
                .is_some_and(DeliveryRecord::is_inflight)
    });

    if state.chat_bot_cache.len() > MAX_CHAT_BOT_CACHE {
        let active_chats: BTreeSet<String> = state
            .tracked_turns
            .values()
            .map(|t| t.chat_id.clone())
            .chain(state.settled_watches.values().map(|w| w.chat_id.clone()))
            .collect();
        let excess = state.chat_bot_cache.len() - MAX_CHAT_BOT_CACHE;
        let drop_keys: Vec<String> = state
            .chat_bot_cache
            .keys()
            .filter(|cid| !active_chats.contains(*cid))
            .take(excess)
            .cloned()
            .collect();
        for k in drop_keys {
            state.chat_bot_cache.remove(&k);
        }
    }
}
