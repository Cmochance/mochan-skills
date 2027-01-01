//! L2 fail-closed state persistence, Orca DB stat fingerprinting, and 24h/200-entry GC.

use crate::fs_guard::{
    VerifiedDir, read_regular_owned_in_dir, stat_path_nofollow, write_private_atomic,
};
use crate::model::{
    DbFileStamp, DeliveryRecord, OrcaDbStamp, ROSTER_TTL_MS, STATE_SCHEMA_VERSION, WatchdogState,
    make_turn_key,
};
use crate::relay_model::is_relay_domain_key;
use std::collections::BTreeSet;
use std::path::Path;

pub const STATE_FILE_NAME: &str = "watchdog_state.json";
pub const LOCK_FILE_NAME: &str = "watchdog.lock";
const MAX_STATE_BYTES: usize = 4 * 1024 * 1024;
const HISTORY_TTL_MS: u64 = 86_400_000;
const MAX_INACTIVE_DELIVERIES: usize = 200;
const MAX_CHAT_BOT_CACHE: usize = 512;
const MAX_UNRESOLVABLE_OPEN_REQ_CHATS: usize = 256;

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
                ino: st.ino,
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
    gc_state_with_open_reqs(state, now_ms, None);
}

/// Extends `gc_state` with open-request-aware GC (legacy wrapper preserving existing signature).
pub fn gc_state_with_open_reqs(
    state: &mut WatchdogState,
    now_ms: u64,
    active_open_req_msg_ids: Option<&BTreeSet<String>>,
) {
    gc_state_with_active_ids(state, now_ms, active_open_req_msg_ids, None);
}

fn gc_alerted_domain_pool(
    alerted: &mut std::collections::BTreeMap<String, u64>,
    now_ms: u64,
    active_ids: &BTreeSet<String>,
    want_relay_domain: bool,
) {
    let mut closed: Vec<(String, u64)> = Vec::new();
    let mut remove: Vec<String> = Vec::new();
    for (mid, ts) in alerted.iter() {
        if is_relay_domain_key(mid) != want_relay_domain || active_ids.contains(mid) {
            continue;
        }
        if now_ms.saturating_sub(*ts) > HISTORY_TTL_MS {
            remove.push(mid.clone());
        } else {
            closed.push((mid.clone(), *ts));
        }
    }
    if closed.len() > MAX_INACTIVE_DELIVERIES {
        closed.sort_by_key(|entry| std::cmp::Reverse(entry.1));
        for (mid, _) in closed.into_iter().skip(MAX_INACTIVE_DELIVERIES) {
            remove.push(mid);
        }
    }
    for mid in remove {
        alerted.remove(&mid);
    }
}

/// Dual-domain GC for deliveries, settled watches, caches, `alerted_request_ids`, and `relay_hop_watches`.
/// Each domain skips BOTH 24h TTL and 200-entry capacity eviction whenever its snapshot is `None`.
pub fn gc_state_with_active_ids(
    state: &mut WatchdogState,
    now_ms: u64,
    active_open_req_msg_ids: Option<&BTreeSet<String>>,
    active_relay_hop_ids: Option<&BTreeSet<String>>,
) {
    let active_turns: BTreeSet<String> = state
        .tracked_turns
        .values()
        .map(|t| make_turn_key(&t.chat_id, t.turn_at_ms))
        .collect();

    let mut inactive: Vec<(String, u64)> = Vec::new();
    let mut to_remove: Vec<String> = Vec::new();

    for (key, rec) in &state.deliveries {
        let active_relay_pickup = active_relay_hop_ids
            .is_some_and(|s| event_key_prefix(key).is_some_and(|p| s.contains(p)));
        let is_active = rec.is_inflight()
            || active_relay_pickup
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

    if let Some(relay_ids) = active_relay_hop_ids {
        state
            .relay_hop_watches
            .retain(|hop_key, _| relay_ids.contains(hop_key));
    }

    if state.chat_bot_cache.len() > MAX_CHAT_BOT_CACHE {
        let active_chats: BTreeSet<String> = state
            .tracked_turns
            .values()
            .map(|t| t.chat_id.clone())
            .chain(state.settled_watches.values().map(|w| w.chat_id.clone()))
            .chain(state.relay_hop_watches.values().map(|w| w.chat_id.clone()))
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

    state
        .unresolvable_open_req_chats
        .retain(|_, ts| now_ms.saturating_sub(*ts) < ROSTER_TTL_MS);
    if state.unresolvable_open_req_chats.len() > MAX_UNRESOLVABLE_OPEN_REQ_CHATS {
        let mut by_age: Vec<(String, u64)> = state
            .unresolvable_open_req_chats
            .iter()
            .map(|(k, ts)| (k.clone(), *ts))
            .collect();
        by_age.sort_by_key(|entry| entry.1);
        let drop_n = by_age.len() - MAX_UNRESOLVABLE_OPEN_REQ_CHATS;
        for (k, _) in by_age.into_iter().take(drop_n) {
            state.unresolvable_open_req_chats.remove(&k);
        }
    }

    if let Some(open_mids) = active_open_req_msg_ids {
        gc_alerted_domain_pool(&mut state.alerted_request_ids, now_ms, open_mids, false);
    }
    if let Some(relay_ids) = active_relay_hop_ids {
        gc_alerted_domain_pool(&mut state.alerted_request_ids, now_ms, relay_ids, true);
    }
}
