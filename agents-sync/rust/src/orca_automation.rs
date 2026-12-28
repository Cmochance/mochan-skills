//! Headless Orca `automations` 4-step dispatch protocol with write-ahead
//! forensic protection markers and fail-closed Step 0 orphan cleanup.

#![cfg(unix)]

use crate::orca_send::{CmdJsonResult, SendOutcome, run_orca_json_cmd};
use crate::path_guard::{VerifiedDir, now_ms, try_list_verified_dir_names, unlink_if_exists};
use crate::state_store::{
    BudgetAlertSyncState, GlobalTargetSyncState, LegacyGlobalSyncState, PendingDispatch,
    RepoSyncState, read_json_optional, write_json_atomic,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

const CLEANUP_DIR_NAME: &str = "automation_cleanup";
const FALLBACK_CLEANUP_DIR_NAME: &str = ".agents_sync_automation_cleanup";
const RUNS_POLL_INTERVAL_MS: u64 = 60;
const STEP0_SWEEP_MAX_MS: u64 = 2_500;
const CLEANUP_REMOVE_GRACE_MS: u64 = 1_500;

fn step0_sweep_deadline(deadline: Instant) -> Instant {
    let now = Instant::now();
    let rem = deadline.saturating_duration_since(now);
    now + (rem / 5).min(Duration::from_millis(STEP0_SWEEP_MAX_MS))
}

fn remove_grace_deadline(deadline: Instant) -> Instant {
    deadline.max(Instant::now() + Duration::from_millis(CLEANUP_REMOVE_GRACE_MS))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CleanupStage {
    RunOutcomeUnknown,
    AbortedNotRunPendingRemove,
    DispatchedPendingRemove,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AutomationCleanupMarker {
    automation_id: String,
    handoff_id: String,
    stage: CleanupStage,
    #[serde(default)]
    run_id: Option<String>,
    created_at_ms: u64,
}

struct CleanupContext {
    state_root: Option<VerifiedDir>,
    cleanup_dir: VerifiedDir,
}

enum HistoryCleanupCheck {
    AlreadyGone,
    SafeToRemove,
    Keep,
}

fn json_val<'a>(obj: &'a Map<String, Value>, path: &[&str]) -> Option<&'a Value> {
    let (first, rest) = path.split_first()?;
    let mut cur = obj.get(*first)?;
    for key in rest {
        cur = cur.as_object()?.get(*key)?;
    }
    Some(cur)
}

fn is_valid_id(s: &str, require_alnum_start: bool) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 128
        && (!require_alnum_start || b[0].is_ascii_alphanumeric())
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

fn resolve_cleanup_context(body_file: &Path) -> Result<CleanupContext, String> {
    let parent = body_file
        .parent()
        .ok_or_else(|| "invalid_path".to_string())?;
    if parent.file_name() == Some(OsStr::new("handoffs"))
        && let Some(state_dir) = parent.parent()
        && state_dir != Path::new("/")
    {
        let state_root = VerifiedDir::ensure_private_dir(state_dir)?;
        let cleanup_dir = state_root.open_or_create_private_child(CLEANUP_DIR_NAME)?;
        return Ok(CleanupContext {
            state_root: Some(state_root),
            cleanup_dir,
        });
    }
    let parent_dir = VerifiedDir::open_existing(parent).map_err(str::to_string)?;
    let cleanup_dir = parent_dir.open_or_create_private_child(FALLBACK_CLEANUP_DIR_NAME)?;
    Ok(CleanupContext {
        state_root: None,
        cleanup_dir,
    })
}

fn collect_referenced_handoff_ids(state_root: &VerifiedDir) -> Result<BTreeSet<String>, String> {
    let mut ids = BTreeSet::new();
    if let Some(gs) = read_json_optional::<LegacyGlobalSyncState>(state_root, "global_state.json")?
        && let Some(u) = gs.frozen_unknown
    {
        ids.insert(u.handoff_id);
    }
    if let Some(bs) = read_json_optional::<BudgetAlertSyncState>(state_root, "budget_state.json")?
        && let Some(u) = bs.frozen_unknown
    {
        ids.insert(u.handoff_id);
    }
    let globals_dir = state_root.open_or_create_private_child("globals")?;
    for name in try_list_verified_dir_names(&globals_dir)? {
        if name.ends_with(".json")
            && let Some(gt) = read_json_optional::<GlobalTargetSyncState>(&globals_dir, &name)?
            && let Some(u) = gt.frozen_unknown
        {
            ids.insert(u.handoff_id);
        }
    }
    let repos_dir = state_root.open_or_create_private_child("repos")?;
    for name in try_list_verified_dir_names(&repos_dir)? {
        if name.ends_with(".json")
            && let Some(rs) = read_json_optional::<RepoSyncState>(&repos_dir, &name)?
            && let Some(u) = rs.frozen_unknown
        {
            ids.insert(u.handoff_id);
        }
    }
    let pending_dir = state_root.open_or_create_private_child("pending")?;
    for name in try_list_verified_dir_names(&pending_dir)? {
        if name.ends_with(".json")
            && let Some(pd) = read_json_optional::<PendingDispatch>(&pending_dir, &name)?
        {
            ids.insert(pd.handoff_id);
        }
    }
    Ok(ids)
}

fn run_auto_cmd(orca_bin: &str, sub: &str, extra: &[&str], deadline: Instant) -> CmdJsonResult {
    let mut args = Vec::with_capacity(extra.len() + 5);
    args.extend_from_slice(&["automations", sub, "--environment", "local"]);
    args.extend_from_slice(extra);
    args.push("--json");
    run_orca_json_cmd(orca_bin, &args, deadline)
}

fn try_remove_automation(orca_bin: &str, auto_id: &str, deadline: Instant) -> bool {
    match run_auto_cmd(orca_bin, "remove", &[auto_id], deadline) {
        CmdJsonResult::OkJson(obj) => {
            json_val(&obj, &["result", "removed"]).and_then(Value::as_bool) == Some(true)
        }
        CmdJsonResult::RejectedJson { error_code, .. } => {
            error_code.as_deref() == Some("not_found")
        }
        _ => false,
    }
}

fn check_history_for_cleanup(
    orca_bin: &str,
    auto_id: &str,
    deadline: Instant,
) -> HistoryCleanupCheck {
    match run_auto_cmd(orca_bin, "runs", &["--id", auto_id], deadline) {
        CmdJsonResult::RejectedJson { error_code, .. }
            if error_code.as_deref() == Some("not_found") =>
        {
            HistoryCleanupCheck::AlreadyGone
        }
        CmdJsonResult::OkJson(obj) => {
            let Some(runs) = json_val(&obj, &["result", "runs"]).and_then(Value::as_array) else {
                return HistoryCleanupCheck::Keep;
            };
            let settled = runs.iter().all(|it| {
                it.get("status")
                    .and_then(Value::as_str)
                    .is_some_and(|st| !matches!(st, "pending" | "dispatching"))
            });
            if settled {
                HistoryCleanupCheck::SafeToRemove
            } else {
                HistoryCleanupCheck::Keep
            }
        }
        _ => HistoryCleanupCheck::Keep,
    }
}

fn sweep_pending_cleanups(orca_bin: &str, ctx: &CleanupContext, deadline: Instant) {
    let Ok(names) = try_list_verified_dir_names(&ctx.cleanup_dir) else {
        return;
    };
    let mut cached_refs: Option<Result<BTreeSet<String>, String>> = None;
    for name in names {
        if Instant::now() >= deadline {
            break;
        }
        if !name.ends_with(".json") {
            continue;
        }
        let Ok(Some(marker)) =
            read_json_optional::<AutomationCleanupMarker>(&ctx.cleanup_dir, &name)
        else {
            continue;
        };
        if !is_valid_id(&marker.automation_id, true) {
            continue;
        }
        match marker.stage {
            CleanupStage::AbortedNotRunPendingRemove | CleanupStage::DispatchedPendingRemove => {
                if try_remove_automation(orca_bin, &marker.automation_id, deadline) {
                    let _ = unlink_if_exists(&ctx.cleanup_dir, &name);
                }
            }
            CleanupStage::RunOutcomeUnknown => {
                let refs = cached_refs.get_or_insert_with(|| match &ctx.state_root {
                    Some(root) => collect_referenced_handoff_ids(root),
                    None => Err("no_state_root".into()),
                });
                let Ok(ref_set) = refs else { continue };
                if ref_set.contains(&marker.handoff_id) {
                    continue;
                }
                match check_history_for_cleanup(orca_bin, &marker.automation_id, deadline) {
                    HistoryCleanupCheck::AlreadyGone => {
                        let _ = unlink_if_exists(&ctx.cleanup_dir, &name);
                    }
                    HistoryCleanupCheck::SafeToRemove => {
                        if try_remove_automation(orca_bin, &marker.automation_id, deadline) {
                            let _ = unlink_if_exists(&ctx.cleanup_dir, &name);
                        }
                    }
                    HistoryCleanupCheck::Keep => {}
                }
            }
        }
    }
}

fn poll_until_dispatched(
    orca_bin: &str,
    auto_id: &str,
    run_id: &str,
    deadline: Instant,
) -> Result<String, String> {
    loop {
        match run_auto_cmd(orca_bin, "runs", &["--id", auto_id], deadline) {
            CmdJsonResult::OkJson(obj) => {
                let Some(runs) = json_val(&obj, &["result", "runs"]).and_then(Value::as_array)
                else {
                    return Err("automations runs missing result.runs array".into());
                };
                if let Some(item) = runs
                    .iter()
                    .find(|it| it.get("id").and_then(Value::as_str) == Some(run_id))
                {
                    let status = item.get("status").and_then(Value::as_str).unwrap_or("");
                    if status == "dispatched" {
                        return item
                            .get("chatSessionId")
                            .and_then(Value::as_str)
                            .filter(|s| is_valid_id(s, false))
                            .map(String::from)
                            .ok_or_else(|| {
                                "automation run dispatched without valid chatSessionId".into()
                            });
                    }
                    if !matches!(status, "pending" | "dispatching") {
                        return Err("automation run entered non-dispatched status".into());
                    }
                }
                if Instant::now() >= deadline {
                    return Err("automation run did not reach dispatched before deadline".into());
                }
                let rem = deadline.saturating_duration_since(Instant::now());
                thread::sleep(rem.min(Duration::from_millis(RUNS_POLL_INTERVAL_MS)));
            }
            CmdJsonResult::RejectedJson { summary, .. }
            | CmdJsonResult::SpawnError(summary)
            | CmdJsonResult::DeadlineBeforeSpawn(summary)
            | CmdJsonResult::Ambiguous(summary) => return Err(summary),
        }
    }
}

fn handle_aborted_run(
    orca_bin: &str,
    ctx: &CleanupContext,
    marker_file: &str,
    marker: &mut AutomationCleanupMarker,
    deadline: Instant,
    code: &'static str,
    detail: String,
) -> SendOutcome {
    if try_remove_automation(
        orca_bin,
        &marker.automation_id,
        remove_grace_deadline(deadline),
    ) {
        let _ = unlink_if_exists(&ctx.cleanup_dir, marker_file);
    } else {
        marker.stage = CleanupStage::AbortedNotRunPendingRemove;
        let _ = write_json_atomic(&ctx.cleanup_dir, marker_file, marker);
    }
    SendOutcome::definite(code, detail)
}

pub(crate) fn dispatch_via_automation(
    orca_bin: &str,
    bot_name: &str,
    subject: &str,
    prompt: &str,
    body_file: &Path,
    handoff_id: &str,
    deadline: Instant,
) -> SendOutcome {
    let ctx = match resolve_cleanup_context(body_file) {
        Ok(c) => c,
        Err(e) => {
            return SendOutcome::definite(
                "state_write_failed",
                format!("failed opening cleanup dir: {e}"),
            );
        }
    };
    sweep_pending_cleanups(orca_bin, &ctx, step0_sweep_deadline(deadline));

    let create_extra = [
        "--bot",
        bot_name,
        "--runs-in",
        "new",
        "--results-to",
        "none",
        "--disabled",
        "--trigger",
        "weekly",
        "--name",
        subject,
        "--prompt",
        prompt,
    ];
    let auto_id = match run_auto_cmd(orca_bin, "create", &create_extra, deadline) {
        CmdJsonResult::SpawnError(s) | CmdJsonResult::DeadlineBeforeSpawn(s) => {
            return SendOutcome::definite("orca_spawn_failed", s);
        }
        CmdJsonResult::RejectedJson { summary, .. } => {
            return SendOutcome::definite("orca_rejected", summary);
        }
        CmdJsonResult::Ambiguous(s) => return SendOutcome::unknown(s),
        CmdJsonResult::OkJson(obj) => {
            let id = json_val(&obj, &["result", "automation", "id"])
                .and_then(Value::as_str)
                .filter(|s| is_valid_id(s, true));
            match id {
                Some(s) => s.to_string(),
                None => {
                    return SendOutcome::unknown(
                        "automations create missing valid result.automation.id",
                    );
                }
            }
        }
    };

    // Write-ahead protection marker BEFORE starting `automations run`.
    let marker_file = format!("{auto_id}.json");
    let mut marker = AutomationCleanupMarker {
        automation_id: auto_id.clone(),
        handoff_id: handoff_id.to_string(),
        stage: CleanupStage::RunOutcomeUnknown,
        run_id: None,
        created_at_ms: now_ms(),
    };
    if let Err(e) = write_json_atomic(&ctx.cleanup_dir, &marker_file, &marker) {
        let removed = try_remove_automation(orca_bin, &auto_id, remove_grace_deadline(deadline));
        let detail = if removed {
            format!("failed writing protection marker: {e}")
        } else {
            format!("failed writing protection marker (unremoved automation {auto_id}): {e}")
        };
        return SendOutcome::definite("state_write_failed", detail);
    }

    #[cfg(test)]
    let deadline = if tests::take_expire_deadline_before_run() {
        Instant::now() - Duration::from_millis(1)
    } else {
        deadline
    };

    let run_id = match run_auto_cmd(orca_bin, "run", &["--id", &auto_id], deadline) {
        CmdJsonResult::SpawnError(s) | CmdJsonResult::DeadlineBeforeSpawn(s) => {
            return handle_aborted_run(
                orca_bin,
                &ctx,
                &marker_file,
                &mut marker,
                deadline,
                "orca_spawn_failed",
                s,
            );
        }
        CmdJsonResult::RejectedJson { summary, .. } => {
            return handle_aborted_run(
                orca_bin,
                &ctx,
                &marker_file,
                &mut marker,
                deadline,
                "orca_rejected",
                summary,
            );
        }
        CmdJsonResult::Ambiguous(s) => return SendOutcome::unknown(s),
        CmdJsonResult::OkJson(obj) => {
            let id = json_val(&obj, &["result", "runId"])
                .and_then(Value::as_str)
                .filter(|s| is_valid_id(s, true));
            match id {
                Some(s) => s.to_string(),
                None => return SendOutcome::unknown("automations run missing valid result.runId"),
            }
        }
    };

    marker.run_id = Some(run_id.clone());
    let _ = write_json_atomic(&ctx.cleanup_dir, &marker_file, &marker);

    let chat_session_id = match poll_until_dispatched(orca_bin, &auto_id, &run_id, deadline) {
        Ok(sid) => sid,
        Err(detail) => return SendOutcome::unknown(detail),
    };

    marker.stage = CleanupStage::DispatchedPendingRemove;
    let _ = write_json_atomic(&ctx.cleanup_dir, &marker_file, &marker);
    if try_remove_automation(orca_bin, &auto_id, remove_grace_deadline(deadline)) {
        let _ = unlink_if_exists(&ctx.cleanup_dir, &marker_file);
    }
    SendOutcome::Delivered {
        message_id: Some(chat_session_id),
    }
}

#[cfg(test)]
#[path = "orca_automation_tests.rs"]
mod tests;
