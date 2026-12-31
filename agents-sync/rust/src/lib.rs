//! Core orchestration for `agents-sync-probe`: request validation, state locking,
//! lossless legacy global migration, per-host global & repository reconciliation,
//! fair round-robin active-only dispatch, and active-safe artifact pruning.

#[cfg(unix)]
pub mod budget_collect;
pub mod budget_model;
#[cfg(unix)]
pub mod budget_sync;
#[cfg(unix)]
pub mod cli_paths;
pub mod config;
pub mod config_types;
pub mod diff;
#[cfg(unix)]
pub mod dispatch_sched;
#[cfg(unix)]
pub mod global_delivery;
#[cfg(unix)]
pub mod global_sync;
pub mod hash;
#[cfg(unix)]
pub mod launchd;
#[cfg(unix)]
mod launchd_fs;
pub mod lock;
mod orca_automation;
pub mod orca_send;
pub mod path_guard;
#[cfg(unix)]
pub mod repo_delivery;
#[cfg(unix)]
pub mod repo_sync;
#[cfg(unix)]
pub mod run_loop;
pub mod state_store;
pub mod writeback;

use config::{ProbeRequest, ProbeResponse};
use orca_send::CuratorSender;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeCommand {
    StartupSync,
    SyncNow,
    ManualSync,
}

impl ProbeCommand {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "startup-sync" => Some(Self::StartupSync),
            "sync-now" => Some(Self::SyncNow),
            "manual-sync" => Some(Self::ManualSync),
            _ => None,
        }
    }
}

#[cfg(not(unix))]
pub fn execute_request(
    command: ProbeCommand,
    req: &ProbeRequest,
    sender: &dyn CuratorSender,
) -> ProbeResponse {
    execute_request_with_options(command, req, false, sender)
}

#[cfg(not(unix))]
pub fn execute_request_with_options(
    _command: ProbeCommand,
    _req: &ProbeRequest,
    _enforce_quiet_period: bool,
    _sender: &dyn CuratorSender,
) -> ProbeResponse {
    ProbeResponse::error(
        "unsupported_platform",
        "agents-sync requires macOS or Linux",
        false,
    )
}

#[cfg(unix)]
pub fn execute_request(
    command: ProbeCommand,
    req: &ProbeRequest,
    sender: &dyn CuratorSender,
) -> ProbeResponse {
    execute_request_with_options(command, req, false, sender)
}

#[cfg(unix)]
pub fn execute_request_with_options(
    command: ProbeCommand,
    req: &ProbeRequest,
    enforce_quiet_period: bool,
    sender: &dyn CuratorSender,
) -> ProbeResponse {
    use budget_collect::collect_budget_report;
    use budget_sync::{budget_alert_err, phase0_recover_budget_alert, reconcile_budget_alert};
    use config::{EffectiveConfig, UnitOutcome, load_effective_config, validate_clean_abs_path};
    use dispatch_sched::run_dispatch_phase;
    use global_sync::{
        LegacyGlobalMigrationOutcome, reconcile_global_target, reconcile_or_migrate_legacy_global,
    };
    use lock::StateLock;
    use path_guard::VerifiedDir;
    use repo_sync::reconcile_repo;
    use state_store::{
        BUDGET_ALERT_UNIT_ID, collect_all_protected_artifacts, prune_archived_artifacts,
    };
    use std::collections::BTreeSet;

    let state_dir = match validate_clean_abs_path(req.state_dir.trim()) {
        Ok(p) => p.to_path_buf(),
        Err(c) => return ProbeResponse::error(c, "invalid stateDir", false),
    };
    let home_dir = match validate_clean_abs_path(req.home_dir.trim()) {
        Ok(p) => p.to_path_buf(),
        Err(c) => return ProbeResponse::error(c, "invalid homeDir", false),
    };

    let state_root = match VerifiedDir::ensure_private_dir(&state_dir) {
        Ok(d) => d,
        Err(e) => return ProbeResponse::error("state_dir_invalid", e, false),
    };

    let _lock = match StateLock::acquire(&state_root, 2_000) {
        Ok(l) => l,
        Err(code) => return ProbeResponse::error(code, "failed to acquire state lock", true),
    };

    let eff: EffectiveConfig = match load_effective_config(req, &state_root, &home_dir, &state_dir)
    {
        Ok(c) => c,
        Err((code, msg)) => return ProbeResponse::error(code, msg, false),
    };

    let manual_sync = command == ProbeCommand::ManualSync;
    if !req.enabled && !manual_sync {
        return ProbeResponse {
            ok: true,
            retryable: false,
            has_more_pending: false,
            dispatched_count: 0,
            failed_count: 0,
            error_code: None,
            last_error: None,
            retry_after_ms: None,
            attempted_unit_ids: Vec::new(),
            units: Vec::new(),
            delivered_breach_fingerprint: None,
        };
    }

    let excluded_set: BTreeSet<&str> = req.exclude_unit_ids.iter().map(String::as_str).collect();
    let mut effective_manual_covered: BTreeSet<String> =
        req.manual_covered_fingerprints.iter().cloned().collect();
    let mut phase0_confirmed_fp: Option<String> = None;
    let mut just_committed_artifacts: BTreeSet<String> = BTreeSet::new();
    let mut outcomes: Vec<UnitOutcome> = Vec::new();
    let mut legacy_global_active = false;
    let mut budget_ctx = None;

    match reconcile_or_migrate_legacy_global(&state_root, &eff, &mut just_committed_artifacts) {
        LegacyGlobalMigrationOutcome::ReadyForPerHost => {
            budget_ctx = Some(collect_budget_report(&home_dir, &eff));
            if eff.global_enabled {
                for target in &eff.global_targets {
                    let unit_manual =
                        manual_sync && !excluded_set.contains(target.unit_id.as_str());
                    let (out, confirmed) = reconcile_global_target(
                        &state_root,
                        &state_dir,
                        target,
                        &eff.global_targets,
                        &eff.curator_recipient,
                        unit_manual,
                        budget_ctx.as_ref(),
                        &mut just_committed_artifacts,
                    );
                    if let Some(fp) = confirmed {
                        effective_manual_covered.insert(fp.clone());
                        phase0_confirmed_fp = Some(fp);
                    }
                    outcomes.push(out);
                }
            }
        }
        LegacyGlobalMigrationOutcome::LegacyPendingActive {
            outcome,
            dispatch_legacy_global,
        } => {
            if let Some(o) = outcome {
                outcomes.push(o);
            }
            legacy_global_active = dispatch_legacy_global;
        }
        LegacyGlobalMigrationOutcome::Blocked(out) => {
            outcomes.push(out);
        }
    }

    for repo in &eff.repos {
        if repo.enabled {
            let unit_manual = manual_sync && !excluded_set.contains(repo.unit_id.as_str());
            let (out, confirmed) = reconcile_repo(
                &state_root,
                &state_dir,
                repo,
                &eff.curator_recipient,
                unit_manual,
                budget_ctx.as_ref(),
                &mut just_committed_artifacts,
            );
            if let Some(fp) = confirmed {
                effective_manual_covered.insert(fp.clone());
                phase0_confirmed_fp = Some(fp);
            }
            outcomes.push(out);
        }
    }

    if enforce_quiet_period && command == ProbeCommand::SyncNow && eff.quiet_period_secs > 0 {
        let now_ms_u128 = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        for out in &mut outcomes {
            if out.action != "queued" {
                continue;
            }
            let target_path = match out.kind.as_str() {
                "repo" => eff
                    .repos
                    .iter()
                    .find(|r| r.enabled && r.unit_id == out.unit_id)
                    .map(|r| r.repo_path.join("AGENTS.md")),
                "global_target" => eff
                    .global_targets
                    .iter()
                    .find(|t| t.unit_id == out.unit_id)
                    .map(|t| t.path.clone()),
                _ => None,
            };
            if let Some(path) = target_path
                && run_loop::is_target_within_quiet_period(
                    &path,
                    now_ms_u128,
                    eff.quiet_period_secs,
                )
            {
                out.action = "quiet_period_deferred".to_string();
            }
        }
    }

    if let Some(ref report) = budget_ctx {
        match phase0_recover_budget_alert(&state_root, report, &mut just_committed_artifacts) {
            Ok(confirmed) => {
                if let Some(fp) = confirmed {
                    effective_manual_covered.insert(fp.clone());
                    phase0_confirmed_fp = Some(fp);
                }
                let unit_manual = manual_sync && !excluded_set.contains(BUDGET_ALERT_UNIT_ID);
                match reconcile_budget_alert(
                    &state_root,
                    &state_dir,
                    &eff,
                    report,
                    &outcomes,
                    &excluded_set,
                    unit_manual,
                    &effective_manual_covered,
                ) {
                    Ok(Some(o)) => outcomes.push(o),
                    Ok(None) => {}
                    Err((code, detail)) => outcomes.push(budget_alert_err("error", code, detail)),
                }
            }
            Err(e) => {
                outcomes.push(budget_alert_err("error", "state_recovery_failed", e));
            }
        }
    }

    let has_retryable_phase1_error = outcomes.iter().any(|u| {
        !u.ok
            && !matches!(
                u.error_code.as_deref(),
                Some(
                    "orca_rejected"
                        | "orca_spawn_failed"
                        | "orca_send_outcome_unknown"
                        | "delivery_retries_exhausted"
                        | "config_invalid"
                        | "untracked_target_conflict"
                        | "legacy_snapshot_invalid"
                        | "legacy_global_state_blocked"
                        | "oversize_diff_rejected"
                        | "symlink_leaf"
                        | "symlink_or_not_dir"
                        | "invalid_path"
                        | "permission_denied"
                        | "not_regular_file"
                        | "owner_mismatch"
                        | "file_too_large"
                        | "invalid_utf8"
                        | "state_corrupt"
                        | "budget_sample_incomplete"
                )
            )
    });

    let max_budget = req.max_dispatches_per_run.min(16) as usize;
    let disp = run_dispatch_phase(
        &state_root,
        &state_dir,
        &eff,
        legacy_global_active,
        &req.orca_bin,
        manual_sync,
        max_budget,
        &excluded_set,
        &mut outcomes,
        sender,
        budget_ctx.as_ref(),
        &effective_manual_covered,
        &mut just_committed_artifacts,
    );

    if let Ok(mut protected) = collect_all_protected_artifacts(&state_root) {
        protected.extend(just_committed_artifacts);
        prune_archived_artifacts(&state_root, &protected, 20);
    }

    let failed_count = outcomes.iter().filter(|u| !u.ok).count();
    let first_err = outcomes.iter().find(|u| !u.ok);
    let error_code = first_err.and_then(|u| u.error_code.clone());
    let last_error = first_err.and_then(|u| u.detail.clone());
    let retryable = disp.has_retryable_delivery_failure || has_retryable_phase1_error;

    ProbeResponse {
        ok: failed_count == 0,
        retryable,
        has_more_pending: disp.has_more_pending,
        dispatched_count: disp.dispatched_count,
        failed_count,
        error_code,
        last_error,
        retry_after_ms: disp.retry_after_ms,
        attempted_unit_ids: disp.attempted_unit_ids,
        units: outcomes,
        delivered_breach_fingerprint: disp.delivered_breach_fingerprint.or(phase0_confirmed_fp),
    }
}
