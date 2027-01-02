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
    RelayRecord, RelayStatus, is_live_relay_record, validate_chain_instance_id, validate_relay_id,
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

/// Fail-closed authoritative loader for a single `(relay_id, inst)` under per-relay lock.
fn load_instance_segments(
    history_dir: &VerifiedDir,
    relay_id: &str,
    inst: &str,
) -> Result<Vec<RelayHistorySegmentV1>, String> {
    let names = try_list_verified_dir_names(history_dir)?;
    let prefix = format!("{relay_id}__{inst}__");
    let mut out = Vec::new();
    for name in names {
        let parsed = parse_history_segment_filename(&name);
        let matches_inst = name.starts_with(&prefix)
            || parsed
                .as_ref()
                .is_some_and(|(r, i, _)| r == relay_id && i == inst);
        if !matches_inst {
            continue;
        }
        let Some((rid, finst, seg_num)) = parsed else {
            return Err("history_invalid_segment_filename".to_string());
        };
        if rid != relay_id
            || finst != inst
            || format_history_segment_filename(relay_id, inst, seg_num) != name
        {
            return Err("history_invalid_segment_filename".to_string());
        }
        let Some((bytes, _)) =
            read_regular_owned_private_in_dir(history_dir, &name, MAX_HISTORY_SEGMENT_BYTES)
                .map_err(|code| format!("history_segment_read_failed:{code}"))?
        else {
            continue;
        };
        let seg: RelayHistorySegmentV1 = serde_json::from_slice(&bytes)
            .map_err(|_| "history_segment_corrupt_json".to_string())?;
        if seg.schema_version != HISTORY_SCHEMA_VERSION
            || seg.relay_id != relay_id
            || seg.inst != inst
            || seg.segment != seg_num
            || seg.events.len() > MAX_HISTORY_SEGMENT_EVENTS
        {
            return Err("history_segment_invalid_header".to_string());
        }
        out.push(seg);
    }
    out.sort_by_key(|s| s.segment);
    for (idx, seg) in out.iter().enumerate() {
        if seg.segment != (idx as u32) + 1 {
            return Err("history_segment_gap".to_string());
        }
    }
    Ok(out)
}

pub fn sync_relay_history_under_lock(
    store: &RelayStore,
    rec: &RelayRecord,
    kind: HistorySyncKind<'_>,
    now_ms: u64,
) -> Result<(), String> {
    sync_relay_history_with_write_hook(store, rec, kind, now_ms, |_| Ok(()))
}

pub fn sync_relay_history_with_write_hook<F>(
    store: &RelayStore,
    rec: &RelayRecord,
    kind: HistorySyncKind<'_>,
    now_ms: u64,
    mut before_write: F,
) -> Result<(), String>
where
    F: FnMut(&str) -> Result<(), String>,
{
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

    let eff_ts = if matches!(kind, HistorySyncKind::Recovery) {
        let prev_max = segments.iter().map(|s| s.updated_at_ms).max().unwrap_or(0);
        prev_max.max(rec.updated_at_ms)
    } else {
        now_ms
    };

    let mut existing_by_key: BTreeMap<String, RelayHistoryEventV1> = BTreeMap::new();
    for seg in &segments {
        for ev in &seg.events {
            existing_by_key.insert(ev.event_key.clone(), ev.clone());
        }
    }

    let (seg_outcome, clear_ev_outcome) = sync::resolve_outcomes(rec, kind, prev_seg_outcome);
    let staging_root = store.staging_root();
    let updates = sync::build_sync_updates(
        rec,
        &staging_root,
        &project,
        kind,
        clear_ev_outcome,
        eff_ts,
        &mut existing_by_key,
    );

    if matches!(kind, HistorySyncKind::Recovery)
        && updates.is_empty()
        && let Some(last) = segments.last()
        && last.outcome == seg_outcome
        && (project.is_empty() || !last.project.is_empty())
    {
        return Ok(());
    }

    let last_updated_key = updates.last().map(|e| e.event_key.clone());
    let mut dirty = BTreeSet::new();
    if segments.is_empty() {
        segments.push(sync::new_empty_segment(
            rec,
            &project,
            1,
            seg_outcome,
            eff_ts,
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
            eff_ts,
            ev,
        )?;
    }
    sync::finalize_last_segment_metadata(
        &mut segments,
        &mut dirty,
        rec,
        &project,
        seg_outcome,
        eff_ts,
        last_updated_key.as_deref(),
    )?;

    // Write dirty segments in descending segment-number order (higher receiving segment FIRST,
    // source segment SECOND) so a mid-migration crash never loses moved events.
    for &idx in dirty.iter().rev() {
        let seg = &segments[idx];
        let bytes = serde_json::to_vec(seg).map_err(|e| format!("history_serialize_failed:{e}"))?;
        if bytes.len() > MAX_HISTORY_SEGMENT_BYTES {
            return Err("history_segment_too_large".to_string());
        }
        let fname = format_history_segment_filename(&seg.relay_id, &seg.inst, seg.segment);
        before_write(&fname)?;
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
            read_regular_owned_private_in_dir(&hdir, &name, MAX_HISTORY_SEGMENT_BYTES)
        else {
            continue;
        };
        if let Ok(seg) = serde_json::from_slice::<RelayHistorySegmentV1>(&bytes)
            && seg.schema_version == HISTORY_SCHEMA_VERSION
            && seg.relay_id == rid
            && seg.inst == inst
            && seg.segment == seg_num
            && seg.events.len() <= MAX_HISTORY_SEGMENT_EVENTS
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

#[derive(Default)]
struct GcInstGroup {
    max_ts: u64,
    latest_seg: u32,
    latest_outcome: Option<SegmentOutcomeV1>,
    corrupt: bool,
    files: Vec<String>,
}

fn is_protected_live_record(rec: &RelayRecord, now_ms: u64) -> bool {
    is_live_relay_record(rec, now_ms)
        || rec.status == RelayStatus::PausedNeedsHuman
        || rec.pending_op.is_some()
}

pub fn gc_history_instances(store: &RelayStore, now_ms: u64) -> usize {
    let Ok(Some(hdir)) = store.open_existing_history_dir() else {
        return 0;
    };
    let Ok(relay_names) = store.list_relay_file_names() else {
        return 0;
    };
    let mut protected_relay_ids: BTreeSet<String> = BTreeSet::new();
    let mut protected_instances: BTreeSet<(String, String)> = BTreeSet::new();
    for rname in relay_names {
        let Some(rid) = rname.strip_suffix(".json") else {
            continue;
        };
        if validate_relay_id(rid).is_err() {
            continue;
        }
        match store.read_relay(rid) {
            Ok(Some(rec)) => {
                if is_protected_live_record(&rec, now_ms) {
                    protected_instances.insert((rec.relay_id, rec.chain_instance_id));
                }
            }
            Ok(None) => {}
            Err(_) => {
                protected_relay_ids.insert(rid.to_string());
            }
        }
    }

    let Ok(names) = try_list_verified_dir_names(&hdir) else {
        return 0;
    };
    let mut grouped: BTreeMap<(String, String), GcInstGroup> = BTreeMap::new();
    for name in names {
        let Some((rid, inst, seg_num)) = parse_history_segment_filename(&name) else {
            continue;
        };
        let entry = grouped.entry((rid.clone(), inst.clone())).or_default();
        entry.files.push(name.clone());
        match read_regular_owned_private_in_dir(&hdir, &name, MAX_HISTORY_SEGMENT_BYTES) {
            Ok(Some((bytes, _))) => {
                if let Ok(seg) = serde_json::from_slice::<RelayHistorySegmentV1>(&bytes)
                    && seg.schema_version == HISTORY_SCHEMA_VERSION
                    && seg.relay_id == rid
                    && seg.inst == inst
                    && seg.segment == seg_num
                    && seg.events.len() <= MAX_HISTORY_SEGMENT_EVENTS
                {
                    entry.max_ts = entry.max_ts.max(seg.updated_at_ms);
                    if seg.segment >= entry.latest_seg {
                        entry.latest_seg = seg.segment;
                        entry.latest_outcome = Some(seg.outcome);
                    }
                } else {
                    entry.corrupt = true;
                }
            }
            Ok(None) => {}
            Err(_) => {
                entry.corrupt = true;
            }
        }
    }

    let mut to_remove: Vec<(String, String, u64, bool)> = Vec::new();
    let mut cap_candidates: Vec<(u64, String, String)> = Vec::new();
    let mut protected_count = 0usize;

    for ((rid, inst), grp) in grouped {
        if grp.corrupt
            || protected_relay_ids.contains(&rid)
            || protected_instances.contains(&(rid.clone(), inst.clone()))
        {
            protected_count += 1;
            continue;
        }
        if now_ms.saturating_sub(grp.max_ts) > HISTORY_GC_TTL_MS {
            to_remove.push((rid, inst, grp.max_ts, true));
        } else if grp.latest_outcome == Some(SegmentOutcomeV1::Paused) {
            // Paused chains remain exempt from the 500-instance cap until real 90d TTL expires.
            protected_count += 1;
        } else {
            cap_candidates.push((grp.max_ts, rid, inst));
        }
    }

    let total_remaining = protected_count + cap_candidates.len();
    if total_remaining > MAX_HISTORY_INSTANCES {
        let excess = total_remaining - MAX_HISTORY_INSTANCES;
        cap_candidates.sort_by_key(|(ts, _, _)| *ts);
        for (ts, rid, inst) in cap_candidates.into_iter().take(excess) {
            to_remove.push((rid, inst, ts, false));
        }
    }

    let mut removed_instances = 0usize;
    for (rid, inst, orig_max_ts, ttl_expired) in to_remove {
        let Ok(Some(guard)) = store.try_acquire_relay_lock(&rid) else {
            continue;
        };
        let live_protected = match store.read_relay(&rid) {
            Ok(Some(rec)) => {
                rec.chain_instance_id == inst && is_protected_live_record(&rec, now_ms)
            }
            Ok(None) => false,
            Err(_) => true,
        };
        if live_protected {
            drop(guard);
            continue;
        }
        let Ok(segs) = load_instance_segments(&hdir, &rid, &inst) else {
            drop(guard);
            continue;
        };
        if segs.is_empty() {
            drop(guard);
            continue;
        }
        let cur_max_ts = segs.iter().map(|s| s.updated_at_ms).max().unwrap_or(0);
        let cur_outcome = segs.last().map(|s| s.outcome);
        let still_eligible = if ttl_expired {
            now_ms.saturating_sub(cur_max_ts) > HISTORY_GC_TTL_MS
        } else {
            cur_outcome != Some(SegmentOutcomeV1::Paused) && cur_max_ts <= orig_max_ts
        };
        if still_eligible {
            let mut any_ok = false;
            for seg in &segs {
                let fname = format_history_segment_filename(&seg.relay_id, &seg.inst, seg.segment);
                if unlink_if_exists(&hdir, &fname).is_ok() {
                    any_ok = true;
                }
            }
            if any_ok {
                removed_instances += 1;
            }
        }
        drop(guard);
    }
    removed_instances
}
