//! Persistent state schemas, VerifiedDir atomic JSON/snapshot I/O,
//! handoff artifact formatting, and active-safe artifact pruning.

use crate::budget_model::{
    MAX_HEADER_PATH_BYTES, MAX_HEADER_PROJECT_BYTES, MAX_HEADER_SOURCE_BYTES,
    sanitize_and_cap_inline, sanitize_markdown_inline,
};
use crate::hash::short12;
#[cfg(unix)]
use crate::path_guard::{
    LeafObservation, MAX_RULE_FILE_BYTES, VerifiedDir, observe_utf8_in_dir,
    stat_entry_mtime_in_dir, try_list_verified_dir_names, unlink_if_exists, write_private_atomic,
};
#[cfg(unix)]
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[cfg(unix)]
use std::collections::BTreeSet;

const MAX_INLINE_DIFF_BYTES: usize = 32 * 1024;
pub const RETRY_BACKOFF_MS: [u64; 3] = [5_000, 15_000, 60_000];
pub const BUDGET_ALERT_UNIT_ID: &str = "budget-alert";
pub const BUDGET_ALERT_KIND: &str = "budget_alert";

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covered_breach_fingerprint: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BudgetAlertSyncState {
    pub delivered_breach_fingerprint: Option<String>,
    pub next_handoff_seq: u64,
    pub frozen_unknown: Option<FrozenUnknownDelivery>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covered_breach_fingerprint: Option<String>,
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
    budget_section_markdown: Option<&str>,
) -> String {
    let mut out = String::new();
    if let Some((prev_id, is_calibration)) = supersedes_unknown {
        let safe_prev = sanitize_and_cap_inline(prev_id, 128);
        if is_calibration {
            out.push_str(&format!(
                "> Calibration handoff superseding unknown delivery `{safe_prev}` (rolling back to confirmed baseline `{}`).\n\n",
                short12(target_sha)
            ));
        } else {
            out.push_str(&format!(
                "> Merged replacement handoff superseding previous unknown delivery `{safe_prev}` for idempotent Curator reconciliation.\n\n"
            ));
        }
    }
    let safe_hid = sanitize_and_cap_inline(handoff_id, 160);
    let safe_uid = sanitize_and_cap_inline(unit_id, 128);
    let safe_kind = sanitize_and_cap_inline(kind, 64);
    let safe_proj = sanitize_and_cap_inline(project, MAX_HEADER_PROJECT_BYTES);
    let safe_src = sanitize_and_cap_inline(source_label, MAX_HEADER_SOURCE_BYTES);
    let safe_diff = sanitize_and_cap_inline(diff_path_str, MAX_HEADER_PATH_BYTES);
    out.push_str(&format!("# AGENTS.md Sync Handoff ({safe_hid})\n\n"));
    out.push_str(&format!("- **handoff_id**: `{safe_hid}`\n"));
    out.push_str(&format!("- **unit_id**: `{safe_uid}` (`{safe_kind}`)\n"));
    out.push_str(&format!("- **project**: `{safe_proj}`\n"));
    out.push_str(&format!("- **source**: `{safe_src}`\n"));
    out.push_str(&format!("- **base_sha256**: `{base_sha}`\n"));
    out.push_str(&format!("- **target_sha256**: `{target_sha}`\n"));
    out.push_str(&format!("- **diff_artifact**: `{safe_diff}`\n"));
    if let Some(sec) = budget_section_markdown {
        out.push('\n');
        out.push_str(sec);
        if !sec.ends_with('\n') {
            out.push('\n');
        }
    }
    if !configured_global_targets.is_empty() {
        out.push_str("\n- **configured_global_targets**:\n");
        for (label, path) in configured_global_targets {
            out.push_str(&format!(
                "  - `{}`: `{}`\n",
                sanitize_markdown_inline(label),
                sanitize_markdown_inline(path)
            ));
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
pub fn load_budget_state_optional(
    state_root: &VerifiedDir,
) -> Result<Option<BudgetAlertSyncState>, String> {
    read_json_optional(state_root, "budget_state.json")
}

#[cfg(unix)]
pub fn load_budget_state(state_root: &VerifiedDir) -> Result<BudgetAlertSyncState, String> {
    Ok(load_budget_state_optional(state_root)?.unwrap_or_default())
}

#[cfg(unix)]
pub fn save_budget_state(
    state_root: &VerifiedDir,
    state: &BudgetAlertSyncState,
) -> Result<(), String> {
    write_json_atomic(state_root, "budget_state.json", state)
}

#[cfg(unix)]
pub fn record_pending_artifact_names(pd: &PendingDispatch, set: &mut BTreeSet<String>) {
    if !pd.diff_file.is_empty() {
        set.insert(pd.diff_file.clone());
    }
    if !pd.handoff_file.is_empty() {
        set.insert(pd.handoff_file.clone());
    }
    if !pd.handoff_id.is_empty() {
        set.insert(format!("budget-{}.json", pd.handoff_id));
    }
}

#[cfg(unix)]
fn record_frozen_artifact_names(u: &FrozenUnknownDelivery, set: &mut BTreeSet<String>) {
    if !u.diff_file.is_empty() {
        set.insert(u.diff_file.clone());
    }
    if !u.handoff_file.is_empty() {
        set.insert(u.handoff_file.clone());
    }
    if !u.handoff_id.is_empty() {
        set.insert(format!("budget-{}.json", u.handoff_id));
    }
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
    pub budget_report: Option<&'a crate::budget_model::BudgetReport>,
    pub focus_repo_id: Option<&'a str>,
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

    let (budget_section, covered_breach_fingerprint) = if let Some(report) = p.budget_report {
        let budgets = state_root
            .open_or_create_private_child("budgets")
            .map_err(|e| ("state_write_failed", e))?;
        let budget_file = format!("budget-{handoff_id}.json");
        write_json_atomic(&budgets, &budget_file, report).map_err(|e| ("state_write_failed", e))?;
        let budget_abs = state_dir.join("budgets").join(&budget_file);
        let sec = crate::budget_model::render_handoff_budget_section(
            report,
            &budget_abs.to_string_lossy(),
            p.seq,
            Some(p.source_label),
            p.focus_repo_id,
        );
        let fp = if report.complete {
            report.breach_fingerprint.clone()
        } else {
            None
        };
        (Some(sec), fp)
    } else {
        (None, None)
    };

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
        budget_section.as_deref(),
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
        covered_breach_fingerprint,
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
        record_frozen_artifact_names(&u, &mut set);
    }
    if let Some(bs) = load_budget_state_optional(state_root)?
        && let Some(u) = bs.frozen_unknown
    {
        record_frozen_artifact_names(&u, &mut set);
    }

    let globals_dir = state_root.open_or_create_private_child("globals")?;
    for name in try_list_verified_dir_names(&globals_dir)? {
        if !name.ends_with(".json") {
            continue;
        }
        if let Some(gt) = read_json_optional::<GlobalTargetSyncState>(&globals_dir, &name)?
            && let Some(u) = gt.frozen_unknown
        {
            record_frozen_artifact_names(&u, &mut set);
        }
    }

    let pending_dir = state_root.open_or_create_private_child("pending")?;
    for name in try_list_verified_dir_names(&pending_dir)? {
        if !name.ends_with(".json") {
            continue;
        }
        if let Some(pd) = read_json_optional::<PendingDispatch>(&pending_dir, &name)? {
            record_pending_artifact_names(&pd, &mut set);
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
            record_frozen_artifact_names(&u, &mut set);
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
    for sub in ["diffs", "handoffs", "budgets"] {
        let Ok(dir) = state_root.open_or_create_private_child(sub) else {
            continue;
        };
        let Ok(names) = try_list_verified_dir_names(&dir) else {
            continue;
        };
        let mut candidates: Vec<(i64, i64, String)> = names
            .into_iter()
            .filter(|name| !protected_files.contains(name))
            .filter_map(|name| {
                stat_entry_mtime_in_dir(&dir, &name)
                    .ok()
                    .map(|(sec, nsec)| (sec, nsec, name))
            })
            .collect();
        candidates.sort();
        if candidates.len() <= keep {
            continue;
        }
        let drop_n = candidates.len() - keep;
        for (_, _, name) in candidates.into_iter().take(drop_n) {
            let _ = unlink_if_exists(&dir, &name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget_model::{
        BudgetInputs, RuleFileCategory, SampledRuleFile, evaluate_budget,
        render_handoff_budget_section,
    };

    #[test]
    fn huge_project_and_targets_cannot_push_budget_snapshot_past_26200_prefix() {
        let mut inp = BudgetInputs {
            single_files: Vec::new(),
            codex_global_path: "/home/u/.codex/AGENTS.md".into(),
            codex_global_bytes: 0,
            codex_global_sha256: None,
            gemini_global_path: "/home/u/.gemini/config/AGENTS.md".into(),
            gemini_global_bytes: 0,
            gemini_global_sha256: None,
            agy_plugin_rules: Vec::new(),
            active_repos: Vec::new(),
            diagnostics: Vec::new(),
        };
        for i in 0..80 {
            inp.single_files.push(SampledRuleFile {
                category: RuleFileCategory::OrcaBotRule,
                id: format!("b{i}"),
                label: format!("bot|换行\n反引号`测试_{i:03}"),
                path: format!("/tmp/路径|反引号`换行\n[测试]_{i:03}.md"),
                bytes: 25_000 + i,
                sha256: format!("sha_{i:03}"),
            });
        }
        let report = evaluate_budget(&inp);
        let budget_art = "/tmp/state/budgets/budget-as-repo-alpha-s9-aaa-bbb.json";
        let section = render_handoff_budget_section(&report, budget_art, 9, None, None);

        let huge_project = "P".repeat(29_000);
        let targets: Vec<(String, String)> = (0..120)
            .map(|i| (format!("host_{i}"), format!("/home/u/.host_{i}/AGENTS.md")))
            .collect();
        let big_diff = format!("+{}\n", "中文diff行".repeat(4_000));
        assert!(big_diff.len() > 40_000);

        let md = format_handoff_markdown(
            "as-repo-alpha-s9-aaa-bbb",
            "repo-alpha",
            "repo",
            &huge_project,
            "/tmp/repos/alpha/AGENTS.md",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "/tmp/state/diffs/diff-as-repo-alpha-s9-aaa-bbb.diff",
            &big_diff,
            None,
            &targets,
            Some(&section),
        );
        let prompt = crate::orca_send::build_safe_automation_prompt(&md);

        // Verify project line is capped <= 512 B inside backticks
        let proj_line = prompt
            .lines()
            .find(|l| l.starts_with("- **project**: `"))
            .expect("project line");
        let proj_val = proj_line
            .strip_prefix("- **project**: `")
            .and_then(|s| s.strip_suffix('`'))
            .expect("project value");
        assert!(proj_val.len() <= MAX_HEADER_PROJECT_BYTES);
        assert!(proj_val.ends_with("...(truncated)"));

        // Verify budget section & artifact path appear BEFORE configured_global_targets and inside 26,200 B prefix
        let b_pos = prompt
            .find("## Rule Byte-Budget Snapshot")
            .expect("budget heading");
        let art_pos = prompt.find(budget_art).expect("budget_artifact path");
        let omit_pos = prompt.find("item(s) omitted").expect("omission footer");
        assert!(b_pos < 26_200);
        assert!(art_pos < 26_200);
        assert!(omit_pos < 26_200);
        if let Some(t_pos) = prompt.find("- **configured_global_targets**:") {
            assert!(
                omit_pos < t_pos,
                "budget snapshot must precede targets list"
            );
        }
    }

    #[test]
    fn legacy_pending_and_frozen_json_without_covered_fp_deserialize_as_none() {
        let pending_json = r#"{
            "unit_id":"repo-a","kind":"repo","recipient":"bot:curator","subject":"s",
            "handoff_id":"h1","seq":1,"base_sha256":"a","target_sha256":"b",
            "diff_file":"d.diff","handoff_file":"h.md","status":"prepared",
            "attempt_count":0,"next_retry_after_ms":0
        }"#;
        let pd: PendingDispatch = serde_json::from_str(pending_json).expect("parse legacy pending");
        assert_eq!(pd.covered_breach_fingerprint, None);

        let frozen_json = r#"{
            "handoff_id":"h1","seq":1,"base_sha256":"a","unknown_target_sha256":"b",
            "diff_file":"d.diff","handoff_file":"h.md","unknown_snapshot_file":"u.md",
            "created_at_ms":123
        }"#;
        let fu: FrozenUnknownDelivery =
            serde_json::from_str(frozen_json).expect("parse legacy frozen");
        assert_eq!(fu.covered_breach_fingerprint, None);
    }
}
