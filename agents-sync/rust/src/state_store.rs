//! Persistent state schemas, VerifiedDir atomic JSON/snapshot I/O,
//! handoff artifact formatting, and active-safe artifact pruning.

use crate::hash::short12;
#[cfg(unix)]
use crate::path_guard::{
    LeafObservation, MAX_RULE_FILE_BYTES, VerifiedDir, observe_utf8_in_dir,
    try_list_verified_dir_names, unlink_if_exists, write_private_atomic,
};
#[cfg(unix)]
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[cfg(unix)]
use std::collections::BTreeSet;

const MAX_INLINE_DIFF_BYTES: usize = 32 * 1024;
pub const RETRY_BACKOFF_MS: [u64; 3] = [5_000, 15_000, 60_000];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirrorIntentKind {
    Seed,
    Edit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirrorIntent {
    pub target_sha256: String,
    pub kind: MirrorIntentKind,
    pub planned_paths: BTreeMap<String, Option<String>>,
    pub completed_paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetTrack {
    pub last_known_sha256: String,
    pub last_mode: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrozenUnknownDelivery {
    pub handoff_id: String,
    pub seq: u64,
    pub base_sha256: String,
    pub unknown_target_sha256: String,
    pub diff_file: String,
    pub handoff_file: String,
    pub unknown_snapshot_file: String,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyGlobalSyncState {
    pub delivered_sha256: Option<String>,
    pub local_desired_sha256: Option<String>,
    pub next_handoff_seq: u64,
    pub intent: Option<MirrorIntent>,
    pub frozen_unknown: Option<FrozenUnknownDelivery>,
    #[serde(default)]
    pub targets: BTreeMap<String, TargetTrack>,
    #[serde(default)]
    pub migrated_to_per_host: bool,
}

pub type GlobalSyncState = LegacyGlobalSyncState;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GlobalTargetSyncState {
    pub delivered_sha256: Option<String>,
    pub local_desired_sha256: Option<String>,
    pub next_handoff_seq: u64,
    pub frozen_unknown: Option<FrozenUnknownDelivery>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RepoSyncState {
    pub delivered_sha256: Option<String>,
    pub local_desired_sha256: Option<String>,
    pub migrated_from_legacy: bool,
    pub next_handoff_seq: u64,
    pub frozen_unknown: Option<FrozenUnknownDelivery>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchStatus {
    Prepared,
    InFlight,
    SentReceipt { message_id: Option<String> },
    DefiniteFailed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingDispatch {
    pub unit_id: String,
    pub kind: String,
    pub recipient: String,
    pub subject: String,
    pub handoff_id: String,
    pub seq: u64,
    pub base_sha256: String,
    pub target_sha256: String,
    pub diff_file: String,
    pub handoff_file: String,
    pub status: DispatchStatus,
    pub attempt_count: u32,
    pub next_retry_after_ms: u64,
    #[serde(default)]
    pub resolves_unknown_seq: Option<u64>,
    #[serde(default)]
    pub is_calibration: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SchedulerCursor {
    pub last_dispatched_unit: Option<String>,
}

pub fn make_handoff_id(unit_id: &str, seq: u64, base_sha: &str, target_sha: &str) -> String {
    format!(
        "as-{unit_id}-s{seq}-{}-{}",
        short12(base_sha),
        short12(target_sha)
    )
}

#[allow(clippy::too_many_arguments)]
pub fn format_handoff_markdown(
    handoff_id: &str,
    unit_id: &str,
    kind: &str,
    project: &str,
    source_label: &str,
    base_sha: &str,
    target_sha: &str,
    diff_path_str: &str,
    diff_text: &str,
    supersedes_unknown: Option<(&str, bool)>,
    configured_global_targets: &[(String, String)],
) -> String {
    let mut out = String::new();
    if let Some((prev_id, is_calibration)) = supersedes_unknown {
        if is_calibration {
            out.push_str(&format!(
                "> Calibration handoff superseding unknown delivery `{prev_id}` (rolling back to confirmed baseline `{}`).\n\n",
                short12(target_sha)
            ));
        } else {
            out.push_str(&format!(
                "> Merged replacement handoff superseding previous unknown delivery `{prev_id}` for idempotent Curator reconciliation.\n\n"
            ));
        }
    }
    out.push_str(&format!("# AGENTS.md Sync Handoff ({handoff_id})\n\n"));
    out.push_str(&format!("- **handoff_id**: `{handoff_id}`\n"));
    out.push_str(&format!("- **unit_id**: `{unit_id}` (`{kind}`)\n"));
    out.push_str(&format!("- **project**: `{project}`\n"));
    out.push_str(&format!("- **source**: `{source_label}`\n"));
    out.push_str(&format!("- **base_sha256**: `{base_sha}`\n"));
    out.push_str(&format!("- **target_sha256**: `{target_sha}`\n"));
    out.push_str(&format!("- **diff_artifact**: `{diff_path_str}`\n"));
    if !configured_global_targets.is_empty() {
        out.push_str("- **configured_global_targets**:\n");
        for (label, path) in configured_global_targets {
            out.push_str(&format!("  - `{label}`: `{path}`\n"));
        }
    }
    out.push('\n');
    if diff_text.len() <= MAX_INLINE_DIFF_BYTES {
        out.push_str("## Unified Diff\n\n```diff\n");
        out.push_str(diff_text);
        if !diff_text.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("```\n");
    } else {
        out.push_str(
            "## Unified Diff (truncated preview; read diff_artifact for full patch)\n\n```diff\n",
        );
        let mut end = MAX_INLINE_DIFF_BYTES.min(diff_text.len());
        while end > 0 && !diff_text.is_char_boundary(end) {
            end -= 1;
        }
        out.push_str(&diff_text[..end]);
        out.push_str("\n...\n```\n");
    }
    out
}

#[cfg(unix)]
pub fn read_json_optional<T: DeserializeOwned>(
    dir: &VerifiedDir,
    name: &str,
) -> Result<Option<T>, String> {
    match observe_utf8_in_dir(dir, name.as_bytes(), MAX_RULE_FILE_BYTES) {
        LeafObservation::Missing { .. } => Ok(None),
        LeafObservation::Rejected(code) => Err(format!("read_{name}_rejected:{code}")),
        LeafObservation::Valid(f) => serde_json::from_str(&f.text)
            .map(Some)
            .map_err(|e| format!("parse_{name}_failed:{e}")),
    }
}

#[cfg(unix)]
pub fn write_json_atomic<T: Serialize>(
    dir: &VerifiedDir,
    name: &str,
    val: &T,
) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(val).map_err(|e| format!("serialize_failed:{e}"))?;
    write_private_atomic(dir, name, &bytes)
}

#[cfg(unix)]
pub fn read_snapshot_optional(dir: &VerifiedDir, name: &str) -> Result<Option<String>, String> {
    match observe_utf8_in_dir(dir, name.as_bytes(), MAX_RULE_FILE_BYTES) {
        LeafObservation::Missing { .. } => Ok(None),
        LeafObservation::Rejected(code) => Err(format!("snapshot_{name}_rejected:{code}")),
        LeafObservation::Valid(f) => Ok(Some(f.text)),
    }
}

#[cfg(unix)]
pub fn write_snapshot_atomic(dir: &VerifiedDir, name: &str, content: &[u8]) -> Result<(), String> {
    write_private_atomic(dir, name, content)
}

#[cfg(unix)]
pub fn ensure_pending_snapshot_synced(
    snaps: &VerifiedDir,
    unit_id: &str,
    expected_sha: &str,
    verified_current_bytes: &[u8],
) -> Result<(), (&'static str, String)> {
    let pending_name = format!("{unit_id}.pending.md");
    match read_snapshot_optional(snaps, &pending_name) {
        Ok(Some(existing_text))
            if crate::hash::sha256_hex(existing_text.as_bytes()) == expected_sha =>
        {
            Ok(())
        }
        Ok(_) => write_snapshot_atomic(snaps, &pending_name, verified_current_bytes)
            .map_err(|e| ("state_write_failed", e)),
        Err(e) => Err(("state_read_failed", e)),
    }
}

#[cfg(unix)]
pub fn load_global_state_optional(
    state_root: &VerifiedDir,
) -> Result<Option<LegacyGlobalSyncState>, String> {
    read_json_optional(state_root, "global_state.json")
}

#[cfg(unix)]
pub fn load_global_state(state_root: &VerifiedDir) -> Result<LegacyGlobalSyncState, String> {
    Ok(load_global_state_optional(state_root)?.unwrap_or_default())
}

#[cfg(unix)]
pub fn save_global_state(
    state_root: &VerifiedDir,
    state: &LegacyGlobalSyncState,
) -> Result<(), String> {
    write_json_atomic(state_root, "global_state.json", state)
}

#[cfg(unix)]
pub fn load_global_target_state_optional(
    state_root: &VerifiedDir,
    target_id: &str,
) -> Result<Option<GlobalTargetSyncState>, String> {
    let globals_dir = state_root.open_or_create_private_child("globals")?;
    read_json_optional(&globals_dir, &format!("{target_id}.json"))
}

#[cfg(unix)]
pub fn load_global_target_state(
    state_root: &VerifiedDir,
    target_id: &str,
) -> Result<GlobalTargetSyncState, String> {
    Ok(load_global_target_state_optional(state_root, target_id)?.unwrap_or_default())
}

#[cfg(unix)]
pub fn save_global_target_state(
    state_root: &VerifiedDir,
    target_id: &str,
    state: &GlobalTargetSyncState,
) -> Result<(), String> {
    let globals_dir = state_root.open_or_create_private_child("globals")?;
    write_json_atomic(&globals_dir, &format!("{target_id}.json"), state)
}

#[cfg(unix)]
pub fn load_repo_state(state_root: &VerifiedDir, repo_id: &str) -> Result<RepoSyncState, String> {
    let repos_dir = state_root.open_or_create_private_child("repos")?;
    Ok(read_json_optional(&repos_dir, &format!("{repo_id}.json"))?.unwrap_or_default())
}

#[cfg(unix)]
pub fn save_repo_state(
    state_root: &VerifiedDir,
    repo_id: &str,
    state: &RepoSyncState,
) -> Result<(), String> {
    let repos_dir = state_root.open_or_create_private_child("repos")?;
    write_json_atomic(&repos_dir, &format!("{repo_id}.json"), state)
}

#[cfg(unix)]
pub fn load_pending(
    state_root: &VerifiedDir,
    unit_id: &str,
) -> Result<Option<PendingDispatch>, String> {
    let pending_dir = state_root.open_or_create_private_child("pending")?;
    read_json_optional(&pending_dir, &format!("{unit_id}.json"))
}

#[cfg(unix)]
pub fn save_pending(state_root: &VerifiedDir, pending: &PendingDispatch) -> Result<(), String> {
    let pending_dir = state_root.open_or_create_private_child("pending")?;
    write_json_atomic(&pending_dir, &format!("{}.json", pending.unit_id), pending)
}

#[cfg(unix)]
pub fn remove_pending(state_root: &VerifiedDir, unit_id: &str) -> Result<(), String> {
    let pending_dir = state_root.open_or_create_private_child("pending")?;
    unlink_if_exists(&pending_dir, &format!("{unit_id}.json"))
}

#[cfg(unix)]
pub fn load_scheduler(state_root: &VerifiedDir) -> Result<SchedulerCursor, String> {
    Ok(read_json_optional(state_root, "scheduler.json")?.unwrap_or_default())
}

#[cfg(unix)]
pub fn save_scheduler(state_root: &VerifiedDir, cur: &SchedulerCursor) -> Result<(), String> {
    write_json_atomic(state_root, "scheduler.json", cur)
}

#[cfg(unix)]
pub struct PendingBuildParams<'a> {
    pub unit_id: &'a str,
    pub kind: &'a str,
    pub project: &'a str,
    pub source_label: &'a str,
    pub recipient: &'a str,
    pub subject: &'a str,
    pub old_label: &'a str,
    pub new_label: &'a str,
    pub base_text: &'a str,
    pub base_sha: &'a str,
    pub target_text: &'a str,
    pub target_sha: &'a str,
    pub seq: u64,
    pub supersedes: Option<(&'a str, u64, bool)>,
    pub configured_global_targets: &'a [(String, String)],
}

#[cfg(unix)]
pub fn write_pending_dispatch(
    state_root: &VerifiedDir,
    state_dir: &std::path::Path,
    p: &PendingBuildParams<'_>,
) -> Result<PendingDispatch, (&'static str, String)> {
    let diff_text =
        crate::diff::unified_diff_bounded(p.old_label, p.new_label, p.base_text, p.target_text)
            .map_err(|code| (code, "diff exceeded 2.25 MiB limit".to_string()))?;

    let handoff_id = make_handoff_id(p.unit_id, p.seq, p.base_sha, p.target_sha);
    let diff_file = format!("diff-{handoff_id}.diff");
    let handoff_file = format!("handoff-{handoff_id}.md");

    let snaps = state_root
        .open_or_create_private_child("snapshots")
        .map_err(|e| ("state_write_failed", e))?;
    let diffs = state_root
        .open_or_create_private_child("diffs")
        .map_err(|e| ("state_write_failed", e))?;
    let handoffs = state_root
        .open_or_create_private_child("handoffs")
        .map_err(|e| ("state_write_failed", e))?;

    write_snapshot_atomic(
        &snaps,
        &format!("{}.pending.md", p.unit_id),
        p.target_text.as_bytes(),
    )
    .map_err(|e| ("state_write_failed", e))?;
    write_snapshot_atomic(&diffs, &diff_file, diff_text.as_bytes())
        .map_err(|e| ("state_write_failed", e))?;

    let diff_abs = state_dir.join("diffs").join(&diff_file);
    let md = format_handoff_markdown(
        &handoff_id,
        p.unit_id,
        p.kind,
        p.project,
        p.source_label,
        p.base_sha,
        p.target_sha,
        &diff_abs.to_string_lossy(),
        &diff_text,
        p.supersedes.map(|(id, _, cal)| (id, cal)),
        p.configured_global_targets,
    );
    write_snapshot_atomic(&handoffs, &handoff_file, md.as_bytes())
        .map_err(|e| ("state_write_failed", e))?;

    let pd = PendingDispatch {
        unit_id: p.unit_id.to_string(),
        kind: p.kind.to_string(),
        recipient: p.recipient.to_string(),
        subject: p.subject.to_string(),
        handoff_id,
        seq: p.seq,
        base_sha256: p.base_sha.to_string(),
        target_sha256: p.target_sha.to_string(),
        diff_file,
        handoff_file,
        status: DispatchStatus::Prepared,
        attempt_count: 0,
        next_retry_after_ms: 0,
        resolves_unknown_seq: p.supersedes.map(|(_, s, _)| s),
        is_calibration: p.supersedes.is_some_and(|(_, _, cal)| cal),
    };
    save_pending(state_root, &pd).map_err(|e| ("state_write_failed", e))?;
    Ok(pd)
}

#[cfg(unix)]
pub fn collect_all_protected_artifacts(
    state_root: &VerifiedDir,
) -> Result<BTreeSet<String>, String> {
    let mut set = BTreeSet::new();
    if let Some(gs) = load_global_state_optional(state_root)?
        && let Some(u) = gs.frozen_unknown
    {
        set.insert(u.diff_file);
        set.insert(u.handoff_file);
    }

    let globals_dir = state_root.open_or_create_private_child("globals")?;
    for name in try_list_verified_dir_names(&globals_dir)? {
        if !name.ends_with(".json") {
            continue;
        }
        if let Some(gt) = read_json_optional::<GlobalTargetSyncState>(&globals_dir, &name)?
            && let Some(u) = gt.frozen_unknown
        {
            set.insert(u.diff_file);
            set.insert(u.handoff_file);
        }
    }

    let pending_dir = state_root.open_or_create_private_child("pending")?;
    for name in try_list_verified_dir_names(&pending_dir)? {
        if !name.ends_with(".json") {
            continue;
        }
        if let Some(pd) = read_json_optional::<PendingDispatch>(&pending_dir, &name)? {
            set.insert(pd.diff_file);
            set.insert(pd.handoff_file);
        }
    }

    let repos_dir = state_root.open_or_create_private_child("repos")?;
    for name in try_list_verified_dir_names(&repos_dir)? {
        if !name.ends_with(".json") {
            continue;
        }
        if let Some(rs) = read_json_optional::<RepoSyncState>(&repos_dir, &name)?
            && let Some(u) = rs.frozen_unknown
        {
            set.insert(u.diff_file);
            set.insert(u.handoff_file);
        }
    }
    Ok(set)
}

#[cfg(unix)]
pub fn prune_archived_artifacts(
    state_root: &VerifiedDir,
    protected_files: &BTreeSet<String>,
    keep: usize,
) {
    for sub in ["diffs", "handoffs"] {
        let Ok(dir) = state_root.open_or_create_private_child(sub) else {
            continue;
        };
        let Ok(names) = try_list_verified_dir_names(&dir) else {
            continue;
        };
        let mut candidates: Vec<String> = names
            .into_iter()
            .filter(|name| !protected_files.contains(name))
            .collect();
        candidates.sort();
        if candidates.len() <= keep {
            continue;
        }
        let drop_n = candidates.len() - keep;
        for name in candidates.into_iter().take(drop_n) {
            let _ = unlink_if_exists(&dir, &name);
        }
    }
}
