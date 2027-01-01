//! Segmented per-instance persistent relay hop/pause/terminal fact store.
//!
//! Maintained exclusively by `orca-bot-relay` under the per-relay `FlockGuard` so
//! completed/paused/canceled/unconfirmed relay chains survive `>32`-hop truncation,
//! staging directory cleanup, `clear --purge`, and cold restarts without losing
//! sub-20s coordinator decision pauses.

#[path = "relay_history_redact.rs"]
mod redact;
#[path = "relay_history_sync.rs"]
mod sync;

use crate::fs_guard::{
    VerifiedDir, read_regular_owned_private_in_dir, try_list_verified_dir_names, unlink_if_exists,
    write_private_atomic,
};
use crate::relay_model::{
    RelayRecord, is_live_relay_record, validate_chain_instance_id, validate_relay_id,
};
use crate::relay_store::{RelayStore, check_exact_private_dir_mode, open_existing_exact_child_dir};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub const HISTORY_SCHEMA_VERSION: u32 = 1;
pub const MAX_HISTORY_SEGMENTS_PER_INSTANCE: u32 = 16;
pub const MAX_HISTORY_SEGMENT_EVENTS: usize = 64;
pub const MAX_HISTORY_SEGMENT_BYTES: usize = 65_536;
pub const HISTORY_GC_TTL_MS: u64 = 90 * 86_400_000;
pub const MAX_HISTORY_INSTANCES: usize = 500;

pub(crate) const MAX_RAW_REASON_CHARS: usize = 64;
pub(crate) const MAX_TEXT_FIELD_CHARS: usize = 160;
pub(crate) const MAX_SUMMARY_BULLETS: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseReasonV1 {
    PlanFinalized,
    PrReadyForMerge,
    InstalledPendingAcceptance,
    NeedsHuman,
    Blocked,
    R2CapReached,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayOutcomeV1 {
    InProgress,
    Paused,
    Completed,
    Canceled,
    Unconfirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SegmentOutcomeV1 {
    Active,
    Paused,
    Completed,
    Canceled,
    Unconfirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayHistoryEventTypeV1 {
    Hop,
    Pause,
    Terminal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayHistorySegmentV1 {
    pub schema_version: u32,
    pub relay_id: String,
    pub inst: String,
    pub segment: u32,
    pub project: String,
    pub issue: String,
    pub root_session_id: String,
    pub outcome: SegmentOutcomeV1,
    pub updated_at_ms: u64,
    pub events: Vec<RelayHistoryEventV1>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayHistoryEventV1 {
    pub event_key: String,
    pub event_type: RelayHistoryEventTypeV1,
    pub project: String,
    pub issue: String,
    pub relay_id: String,
    pub inst: String,
    pub hop: u32,
    pub role: String,
    pub session_id: String,
    pub started_at_ms: u64,
    pub ended_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_turn_at_ms: Option<u64>,
    pub reason: Option<PauseReasonV1>,
    pub raw_reason: Option<String>,
    pub outcome: RelayOutcomeV1,
    pub subject: String,
    pub summary: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
pub enum HistorySyncKind<'a> {
    Dispatch {
        body: Option<&'a str>,
    },
    Recovery,
    Pause {
        reason: Option<&'a str>,
        body: Option<&'a str>,
    },
    Complete {
        reason: Option<&'a str>,
        body: Option<&'a str>,
    },
    Clear {
        reason: Option<&'a str>,
        had_pending_op: bool,
    },
}

pub fn normalize_pause_reason(raw: &str) -> PauseReasonV1 {
    redact::normalize_pause_reason_impl(raw)
}

pub fn redact_secrets(input: &str) -> String {
    redact::redact_secrets_impl(input)
}

pub fn sanitize_truncated(input: &str, max_chars: usize) -> String {
    redact::sanitize_truncated_impl(input, max_chars)
}

pub fn extract_summary_bullets(body: Option<&str>, fallback_subject: &str) -> Vec<String> {
    redact::extract_summary_bullets_impl(body, fallback_subject)
}

pub fn format_history_segment_filename(relay_id: &str, inst: &str, segment: u32) -> String {
    format!("{relay_id}__{inst}__{segment:04}.json")
}

pub fn parse_history_segment_filename(name: &str) -> Option<(String, String, u32)> {
    let stem = name.strip_suffix(".json")?;
    let (prefix, seg_str) = stem.rsplit_once("__")?;
    if seg_str.len() != 4 || !seg_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let seg = seg_str.parse::<u32>().ok()?;
    if !(1..=MAX_HISTORY_SEGMENTS_PER_INSTANCE).contains(&seg) {
        return None;
    }
    let (relay_id, inst) = prefix.rsplit_once("__")?;
    validate_relay_id(relay_id).ok()?;
    validate_chain_instance_id(inst).ok()?;
    Some((relay_id.to_string(), inst.to_string(), seg))
}

fn load_instance_segments(
    history_dir: &VerifiedDir,
    relay_id: &str,
    inst: &str,
) -> Result<Vec<RelayHistorySegmentV1>, String> {
    let names = try_list_verified_dir_names(history_dir)?;
    let mut out = Vec::new();
    for name in names {
        let Some((rid, finst, seg_num)) = parse_history_segment_filename(&name) else {
            continue;
        };
        if rid != relay_id || finst != inst {
            continue;
        }
        let Ok(Some((bytes, _))) =
            read_regular_owned_private_in_dir(history_dir, &name, MAX_HISTORY_SEGMENT_BYTES * 2)
        else {
            continue;
        };
        if let Ok(seg) = serde_json::from_slice::<RelayHistorySegmentV1>(&bytes)
            && seg.schema_version == HISTORY_SCHEMA_VERSION
            && seg.relay_id == relay_id
            && seg.inst == inst
            && seg.segment == seg_num
        {
            out.push(seg);
        }
    }
    out.sort_by_key(|s| s.segment);
    Ok(out)
}

pub fn sync_relay_history_under_lock(
    store: &RelayStore,
    rec: &RelayRecord,
    kind: HistorySyncKind<'_>,
    now_ms: u64,
) -> Result<(), String> {
    let history_dir = store.open_history_dir()?;
    let mut segments = load_instance_segments(&history_dir, &rec.relay_id, &rec.chain_instance_id)?;
    let prev_seg_outcome = segments.last().map(|s| s.outcome);
    let existing_project = segments.last().map(|s| s.project.as_str()).unwrap_or("");
    let body_opt = match kind {
        HistorySyncKind::Dispatch { body }
        | HistorySyncKind::Pause { body, .. }
        | HistorySyncKind::Complete { body, .. } => body,
        HistorySyncKind::Recovery | HistorySyncKind::Clear { .. } => None,
    };
    let project = sync::derive_project(rec, body_opt, existing_project);

    let mut existing_by_key: BTreeMap<String, RelayHistoryEventV1> = BTreeMap::new();
    for seg in &segments {
        for ev in &seg.events {
            existing_by_key.insert(ev.event_key.clone(), ev.clone());
        }
    }

    let (seg_outcome, clear_ev_outcome) = sync::resolve_outcomes(rec, kind, prev_seg_outcome);
    let updates = sync::build_sync_updates(
        rec,
        &project,
        kind,
        clear_ev_outcome,
        now_ms,
        &mut existing_by_key,
    );

    let mut dirty = BTreeSet::new();
    if segments.is_empty() {
        segments.push(sync::new_empty_segment(
            rec,
            &project,
            1,
            seg_outcome,
            now_ms,
        ));
        dirty.insert(0);
    }
    for ev in updates {
        sync::append_or_update_event(
            &mut segments,
            &mut dirty,
            rec,
            &project,
            seg_outcome,
            now_ms,
            ev,
        );
    }
    let last_idx = segments.len() - 1;
    segments[last_idx].outcome = seg_outcome;
    segments[last_idx].updated_at_ms = now_ms;
    if !project.is_empty() && segments[last_idx].project.is_empty() {
        segments[last_idx].project = project;
    }
    dirty.insert(last_idx);

    for idx in dirty {
        let seg = &segments[idx];
        let bytes = serde_json::to_vec(seg).map_err(|e| format!("history_serialize_failed:{e}"))?;
        if bytes.len() > MAX_HISTORY_SEGMENT_BYTES {
            return Err("history_segment_too_large".to_string());
        }
        let fname = format_history_segment_filename(&seg.relay_id, &seg.inst, seg.segment);
        write_private_atomic(&history_dir, &fname, &bytes)?;
    }
    Ok(())
}

pub fn read_history_segments_readonly(relay_state_dir: &Path) -> Vec<RelayHistorySegmentV1> {
    let Ok(root) = VerifiedDir::open_existing_private(relay_state_dir) else {
        return Vec::new();
    };
    if check_exact_private_dir_mode(&root).is_err() {
        return Vec::new();
    }
    let Ok(Some(hdir)) = open_existing_exact_child_dir(&root, "history") else {
        return Vec::new();
    };
    let Ok(names) = try_list_verified_dir_names(&hdir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for name in names {
        let Some((rid, inst, seg_num)) = parse_history_segment_filename(&name) else {
            continue;
        };
        let Ok(Some((bytes, _))) =
            read_regular_owned_private_in_dir(&hdir, &name, MAX_HISTORY_SEGMENT_BYTES * 2)
        else {
            continue;
        };
        if let Ok(seg) = serde_json::from_slice::<RelayHistorySegmentV1>(&bytes)
            && seg.schema_version == HISTORY_SCHEMA_VERSION
            && seg.relay_id == rid
            && seg.inst == inst
            && seg.segment == seg_num
        {
            out.push(seg);
        }
    }
    out.sort_by(|a, b| {
        a.relay_id
            .cmp(&b.relay_id)
            .then_with(|| a.inst.cmp(&b.inst))
            .then_with(|| a.segment.cmp(&b.segment))
    });
    out
}

pub fn gc_history_instances(store: &RelayStore, now_ms: u64) -> usize {
    let Ok(Some(hdir)) = store.open_existing_history_dir() else {
        return 0;
    };
    let Ok(names) = try_list_verified_dir_names(&hdir) else {
        return 0;
    };
    let active_instances: BTreeSet<(String, String)> = store
        .list_relay_records_strict()
        .unwrap_or_default()
        .into_iter()
        .filter(|r| is_live_relay_record(r, now_ms) || r.pending_op.is_some())
        .map(|r| (r.relay_id, r.chain_instance_id))
        .collect();

    let mut grouped: BTreeMap<(String, String), (u64, Vec<String>)> = BTreeMap::new();
    for name in names {
        let Some((rid, inst, _seg)) = parse_history_segment_filename(&name) else {
            continue;
        };
        let updated =
            read_regular_owned_private_in_dir(&hdir, &name, MAX_HISTORY_SEGMENT_BYTES * 2)
                .ok()
                .flatten()
                .and_then(|(bytes, _)| serde_json::from_slice::<RelayHistorySegmentV1>(&bytes).ok())
                .map(|s| s.updated_at_ms)
                .unwrap_or(0);
        let entry = grouped
            .entry((rid, inst))
            .or_insert_with(|| (0, Vec::new()));
        entry.0 = entry.0.max(updated);
        entry.1.push(name);
    }

    let mut to_remove: Vec<Vec<String>> = Vec::new();
    let mut survivors: Vec<(u64, Vec<String>)> = Vec::new();
    let mut protected_count = 0usize;

    for (key, (max_ts, files)) in grouped {
        if active_instances.contains(&key) {
            protected_count += 1;
            continue;
        }
        if now_ms.saturating_sub(max_ts) > HISTORY_GC_TTL_MS {
            to_remove.push(files);
        } else {
            survivors.push((max_ts, files));
        }
    }

    let total_remaining = protected_count + survivors.len();
    if total_remaining > MAX_HISTORY_INSTANCES {
        let excess = total_remaining - MAX_HISTORY_INSTANCES;
        survivors.sort_by_key(|(ts, _)| *ts);
        for (_, files) in survivors.into_iter().take(excess) {
            to_remove.push(files);
        }
    }

    let mut removed_instances = 0usize;
    for files in to_remove {
        let mut any_ok = false;
        for f in files {
            if unlink_if_exists(&hdir, &f).is_ok() {
                any_ok = true;
            }
        }
        if any_ok {
            removed_instances += 1;
        }
    }
    removed_instances
}
