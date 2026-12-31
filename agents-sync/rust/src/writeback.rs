//! Atomic baseline writeback (`record-writeback`) with two-phase persistent intent
//! and strict zero-business-write rejection guarantees.

#[cfg(unix)]
use crate::budget_collect::collect_budget_report;
#[cfg(unix)]
use crate::config::{
    EffectiveGlobalTarget, EffectiveRepo, ProbeRequest, expand_tilde,
    load_effective_config_readonly, record_adopted_local_config, validate_clean_abs_path,
};
#[cfg(unix)]
use crate::global_delivery::phase0_recover_global_target;
#[cfg(unix)]
use crate::global_sync::{LegacyGlobalMigrationOutcome, reconcile_or_migrate_legacy_global};
#[cfg(unix)]
use crate::hash::sha256_hex;
#[cfg(unix)]
use crate::lock::StateLock;
#[cfg(unix)]
use crate::path_guard::{LeafObservation, MAX_RULE_FILE_BYTES, VerifiedDir, observe_utf8_leaf};
#[cfg(unix)]
use crate::repo_delivery::phase0_recover_repo;
#[cfg(unix)]
use crate::state_store::{
    DispatchStatus, load_global_target_state, load_pending, load_repo_state, read_json_optional,
    read_snapshot_optional, remove_pending, save_global_target_state, save_repo_state,
    write_json_atomic, write_snapshot_atomic,
};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::collections::BTreeSet;
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use std::time::Duration;

pub const WRITEBACK_LOCK_RETRY_DELAYS_MS: [u64; 3] = [300, 800, 1_500];

#[derive(Debug, Clone)]
pub struct WritebackRequest {
    pub state_dir: String,
    pub config_path: String,
    pub explicit_config_path: bool,
    pub home_dir: String,
    pub target_path: String,
    pub expected_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WritebackIntent {
    pub unit_id: String,
    pub kind: String,
    pub target_id: String,
    pub recorded_sha256: String,
    pub staged_snapshot_file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clear_pending_handoff_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WritebackResponse {
    pub ok: bool,
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_sha256: Option<String>,
    #[serde(default)]
    pub cleared_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl WritebackResponse {
    fn error(
        code: impl Into<String>,
        detail: impl Into<String>,
        retryable: bool,
        unit_id: Option<String>,
        kind: Option<String>,
        target_path: Option<String>,
    ) -> Self {
        Self {
            ok: false,
            retryable,
            unit_id,
            kind,
            target_path,
            recorded_sha256: None,
            cleared_pending: false,
            error_code: Some(code.into()),
            detail: Some(detail.into()),
        }
    }
}

fn is_valid_sha256_hex(raw: &str) -> bool {
    raw.len() == 64 && raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(not(unix))]
pub fn execute_record_writeback(_req: &WritebackRequest) -> WritebackResponse {
    WritebackResponse::error(
        "unsupported_platform",
        "agents-sync requires macOS or Linux",
        false,
        None,
        None,
        None,
    )
}

#[cfg(unix)]
enum MatchedTarget<'a> {
    Repo(&'a EffectiveRepo),
    GlobalTarget(&'a EffectiveGlobalTarget),
}

#[cfg(unix)]
impl<'a> MatchedTarget<'a> {
    fn unit_id(&self) -> &str {
        match self {
            Self::Repo(r) => &r.unit_id,
            Self::GlobalTarget(t) => &t.unit_id,
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Repo(_) => "repo",
            Self::GlobalTarget(_) => "global_target",
        }
    }

    fn target_id(&self) -> &str {
        match self {
            Self::Repo(r) => &r.id,
            Self::GlobalTarget(t) => &t.id,
        }
    }
}

#[cfg(unix)]
fn acquire_lock_with_retries(state_root: &VerifiedDir) -> Result<StateLock, &'static str> {
    let mut attempt = 0usize;
    loop {
        match StateLock::acquire(state_root, 2_000) {
            Ok(lock) => return Ok(lock),
            Err("state_lock_busy") if attempt < WRITEBACK_LOCK_RETRY_DELAYS_MS.len() => {
                thread::sleep(Duration::from_millis(
                    WRITEBACK_LOCK_RETRY_DELAYS_MS[attempt],
                ));
                attempt += 1;
            }
            Err(code) => return Err(code),
        }
    }
}

/// Idempotently completes a previously committed `writebacks/<unit_id>.json` intent.
///
/// Returns `Ok(false)` when no intent exists (without creating `writebacks/`),
/// or `Ok(actually_deleted_pending)` after projecting snapshot/state and unlinking the intent.
#[cfg(unix)]
pub fn complete_writeback_intent(state_root: &VerifiedDir, unit_id: &str) -> Result<bool, String> {
    let Some(wb_dir) = state_root.open_existing_private_child("writebacks")? else {
        return Ok(false);
    };
    let intent_file = format!("{unit_id}.json");
    let Some(intent) = read_json_optional::<WritebackIntent>(&wb_dir, &intent_file)? else {
        return Ok(false);
    };

    let expected_stage = format!("{unit_id}.writeback.md");
    let valid_identity = intent.unit_id == unit_id
        && intent.staged_snapshot_file == expected_stage
        && is_valid_sha256_hex(&intent.recorded_sha256)
        && ((intent.kind == "repo"
            && unit_id.strip_prefix("repo-") == Some(intent.target_id.as_str()))
            || (intent.kind == "global_target"
                && unit_id.strip_prefix("global-") == Some(intent.target_id.as_str())));
    if !valid_identity {
        return Err("writeback_intent_corrupt".to_string());
    }

    let snaps = state_root.open_or_create_private_child("snapshots")?;
    let staged_text = match read_snapshot_optional(&snaps, &expected_stage)? {
        Some(t) if !t.is_empty() && sha256_hex(t.as_bytes()) == intent.recorded_sha256 => t,
        _ => return Err("writeback_intent_corrupt".to_string()),
    };

    let delivered_name = format!("{unit_id}.delivered.md");
    write_snapshot_atomic(&snaps, &delivered_name, staged_text.as_bytes())?;

    if intent.kind == "repo" {
        let mut st = load_repo_state(state_root, &intent.target_id)?;
        st.delivered_sha256 = Some(intent.recorded_sha256.clone());
        st.local_desired_sha256 = Some(intent.recorded_sha256.clone());
        save_repo_state(state_root, &intent.target_id, &st)?;
    } else {
        let mut st = load_global_target_state(state_root, &intent.target_id)?;
        st.delivered_sha256 = Some(intent.recorded_sha256.clone());
        st.local_desired_sha256 = Some(intent.recorded_sha256.clone());
        save_global_target_state(state_root, &intent.target_id, &st)?;
    }

    let mut actually_deleted_pending = false;
    if let Some(ref expected_hid) = intent.clear_pending_handoff_id
        && let Some(pd) = load_pending(state_root, unit_id)?
        && matches!(
            pd.status,
            DispatchStatus::Prepared | DispatchStatus::DefiniteFailed
        )
        && pd.handoff_id == *expected_hid
    {
        remove_pending(state_root, unit_id)?;
        actually_deleted_pending = true;
    }

    // Delete commit point FIRST, then staged snapshot.
    crate::path_guard::unlink_if_exists(&wb_dir, &intent_file)?;
    crate::path_guard::unlink_if_exists(&snaps, &expected_stage)?;
    Ok(actually_deleted_pending)
}

#[cfg(unix)]
pub fn execute_record_writeback(req: &WritebackRequest) -> WritebackResponse {
    // Step 1: Out-of-lock pure syntax validation (touches neither state_dir nor sync.lock).
    if !is_valid_sha256_hex(&req.expected_sha256) {
        return WritebackResponse::error(
            "invalid_expected_sha256",
            "expected_sha256 must be 64 lowercase hex ASCII chars",
            false,
            None,
            None,
            None,
        );
    }
    let state_dir = match validate_clean_abs_path(req.state_dir.trim()) {
        Ok(p) => p.to_path_buf(),
        Err(c) => {
            return WritebackResponse::error(c, "invalid stateDir", false, None, None, None);
        }
    };
    let home_dir = match validate_clean_abs_path(req.home_dir.trim()) {
        Ok(p) => p.to_path_buf(),
        Err(c) => {
            return WritebackResponse::error(c, "invalid homeDir", false, None, None, None);
        }
    };
    let resolved_target = match expand_tilde(req.target_path.trim(), &home_dir) {
        Ok(p) => p,
        Err(c) => {
            return WritebackResponse::error(c, "invalid targetPath", false, None, None, None);
        }
    };
    let resolved_target_str = resolved_target.to_string_lossy().to_string();

    // Step 2: Acquire exclusive StateLock with bounded out-of-lock retry delays.
    let state_root = match VerifiedDir::ensure_private_dir(&state_dir) {
        Ok(d) => d,
        Err(e) => {
            return WritebackResponse::error(
                "state_dir_invalid",
                e,
                false,
                None,
                None,
                Some(resolved_target_str),
            );
        }
    };
    let _lock = match acquire_lock_with_retries(&state_root) {
        Ok(l) => l,
        Err(code) => {
            return WritebackResponse::error(
                code,
                "failed to acquire state lock",
                code == "state_lock_busy",
                None,
                None,
                Some(resolved_target_str),
            );
        }
    };

    // Step 3: Read-only config resolution & enabled whitelist target matching.
    let probe_req = ProbeRequest {
        state_dir: state_dir.to_string_lossy().to_string(),
        config_path: req.config_path.clone(),
        explicit_config_path: req.explicit_config_path,
        home_dir: home_dir.to_string_lossy().to_string(),
        orca_bin: String::new(),
        curator_recipient: String::new(),
        enabled: true,
        max_dispatches_per_run: 1,
        exclude_unit_ids: Vec::new(),
        manual_covered_fingerprints: Vec::new(),
    };
    let (eff, cfg_path, has_local_cfg) = match load_effective_config_readonly(
        &probe_req,
        Some(&state_root),
        &home_dir,
        &state_dir,
    ) {
        Ok(v) => v,
        Err((code, msg)) => {
            return WritebackResponse::error(
                code,
                msg,
                false,
                None,
                None,
                Some(resolved_target_str),
            );
        }
    };

    let matched = if let Some(repo) = eff
        .repos
        .iter()
        .find(|r| r.enabled && r.repo_path.join("AGENTS.md") == resolved_target)
    {
        MatchedTarget::Repo(repo)
    } else if eff.global_enabled
        && let Some(target) = eff
            .global_targets
            .iter()
            .find(|t| t.path == resolved_target)
    {
        MatchedTarget::GlobalTarget(target)
    } else {
        return WritebackResponse::error(
            "untracked_target",
            format!(
                "target path is not an enabled tracked rule file: {}",
                resolved_target.display()
            ),
            false,
            None,
            None,
            Some(resolved_target_str),
        );
    };

    let unit_id = matched.unit_id().to_string();
    let kind = matched.kind().to_string();
    let target_id = matched.target_id().to_string();

    // Step 4: Idempotently finish any previously committed writeback intent for this unit.
    if let Err(e) = complete_writeback_intent(&state_root, &unit_id) {
        return WritebackResponse::error(
            "state_recovery_failed",
            e,
            false,
            Some(unit_id),
            Some(kind),
            Some(resolved_target_str),
        );
    }

    // Step 5: Read target & verify expected_sha256 BEFORE any business state writes.
    let observed = match observe_utf8_leaf(&resolved_target, MAX_RULE_FILE_BYTES) {
        LeafObservation::Missing { .. } => {
            return WritebackResponse::error(
                "target_missing",
                format!("target file missing: {}", resolved_target.display()),
                false,
                Some(unit_id),
                Some(kind),
                Some(resolved_target_str),
            );
        }
        LeafObservation::Rejected(code) => {
            return WritebackResponse::error(
                code,
                format!("target file rejected: {code}"),
                false,
                Some(unit_id),
                Some(kind),
                Some(resolved_target_str),
            );
        }
        LeafObservation::Valid(f) => f,
    };
    if observed.size == 0 {
        return WritebackResponse::error(
            "empty_target_file",
            "refusing to record 0-byte empty target file",
            false,
            Some(unit_id),
            Some(kind),
            Some(resolved_target_str),
        );
    }
    if observed.sha256 != req.expected_sha256 {
        return WritebackResponse::error(
            "sha256_mismatch",
            format!(
                "on-disk sha256 {} does not match expected {}",
                observed.sha256, req.expected_sha256
            ),
            false,
            Some(unit_id),
            Some(kind),
            Some(resolved_target_str),
        );
    }
    // Pin `observed.bytes` & `observed.sha256` from here onward; never re-read target disk file.

    // Step 6: Post-validation adoption, legacy migration, Phase 0 recovery, and frozen guard.
    if has_local_cfg && let Err(c) = record_adopted_local_config(&state_root, &cfg_path) {
        return WritebackResponse::error(
            c,
            "failed to persist config_mode.json",
            false,
            Some(unit_id),
            Some(kind),
            Some(resolved_target_str),
        );
    }

    let mut just_committed_artifacts = BTreeSet::new();
    if matches!(matched, MatchedTarget::GlobalTarget(_)) {
        match reconcile_or_migrate_legacy_global(&state_root, &eff, &mut just_committed_artifacts) {
            LegacyGlobalMigrationOutcome::ReadyForPerHost => {}
            LegacyGlobalMigrationOutcome::LegacyPendingActive { .. }
            | LegacyGlobalMigrationOutcome::Blocked(_) => {
                return WritebackResponse::error(
                    "legacy_global_state_blocked",
                    "legacy global state must be reconciled before per-host writeback",
                    false,
                    Some(unit_id),
                    Some(kind),
                    Some(resolved_target_str),
                );
            }
        }
    }

    let existing_pending = match load_pending(&state_root, &unit_id) {
        Ok(p) => p,
        Err(e) => {
            return WritebackResponse::error(
                "state_read_failed",
                e,
                false,
                Some(unit_id),
                Some(kind),
                Some(resolved_target_str),
            );
        }
    };
    let budget_report = existing_pending
        .as_ref()
        .is_some_and(|p| matches!(p.status, DispatchStatus::SentReceipt { .. }))
        .then(|| collect_budget_report(&home_dir, &eff));

    let frozen_handoff = match matched {
        MatchedTarget::Repo(repo) => {
            let mut st = match load_repo_state(&state_root, &repo.id) {
                Ok(s) => s,
                Err(e) => {
                    return WritebackResponse::error(
                        "state_read_failed",
                        e,
                        false,
                        Some(unit_id),
                        Some(kind),
                        Some(resolved_target_str),
                    );
                }
            };
            if let Err(e) = phase0_recover_repo(
                &state_root,
                repo,
                &mut st,
                budget_report.as_ref(),
                &mut just_committed_artifacts,
            ) {
                return WritebackResponse::error(
                    "state_recovery_failed",
                    e,
                    false,
                    Some(unit_id),
                    Some(kind),
                    Some(resolved_target_str),
                );
            }
            st.frozen_unknown.map(|u| u.handoff_id)
        }
        MatchedTarget::GlobalTarget(target) => {
            let mut st = match load_global_target_state(&state_root, &target.id) {
                Ok(s) => s,
                Err(e) => {
                    return WritebackResponse::error(
                        "state_read_failed",
                        e,
                        false,
                        Some(unit_id),
                        Some(kind),
                        Some(resolved_target_str),
                    );
                }
            };
            if let Err(e) = phase0_recover_global_target(
                &state_root,
                target,
                &mut st,
                budget_report.as_ref(),
                &mut just_committed_artifacts,
            ) {
                return WritebackResponse::error(
                    "state_recovery_failed",
                    e,
                    false,
                    Some(unit_id),
                    Some(kind),
                    Some(resolved_target_str),
                );
            }
            st.frozen_unknown.map(|u| u.handoff_id)
        }
    };

    if let Some(hid) = frozen_handoff {
        return WritebackResponse::error(
            "unit_frozen_unknown",
            format!("unit is frozen on unknown delivery {hid}; resolve manually first"),
            false,
            Some(unit_id),
            Some(kind),
            Some(resolved_target_str),
        );
    }

    // Step 7: Two-phase persistent intent commit & idempotent projection.
    let clear_pending_handoff_id = match load_pending(&state_root, &unit_id) {
        Ok(Some(p))
            if matches!(
                p.status,
                DispatchStatus::Prepared | DispatchStatus::DefiniteFailed
            ) =>
        {
            Some(p.handoff_id)
        }
        Ok(_) => None,
        Err(e) => {
            return WritebackResponse::error(
                "state_read_failed",
                e,
                false,
                Some(unit_id),
                Some(kind),
                Some(resolved_target_str),
            );
        }
    };

    let expected_stage = format!("{unit_id}.writeback.md");
    let snaps = match state_root.open_or_create_private_child("snapshots") {
        Ok(d) => d,
        Err(e) => {
            return WritebackResponse::error(
                "state_write_failed",
                e,
                false,
                Some(unit_id),
                Some(kind),
                Some(resolved_target_str),
            );
        }
    };
    if let Err(e) = write_snapshot_atomic(&snaps, &expected_stage, &observed.bytes) {
        return WritebackResponse::error(
            "state_write_failed",
            e,
            false,
            Some(unit_id),
            Some(kind),
            Some(resolved_target_str),
        );
    }
    let wb_dir = match state_root.open_or_create_private_child("writebacks") {
        Ok(d) => d,
        Err(e) => {
            return WritebackResponse::error(
                "state_write_failed",
                e,
                false,
                Some(unit_id),
                Some(kind),
                Some(resolved_target_str),
            );
        }
    };
    let intent = WritebackIntent {
        unit_id: unit_id.clone(),
        kind: kind.clone(),
        target_id,
        recorded_sha256: observed.sha256.clone(),
        staged_snapshot_file: expected_stage,
        clear_pending_handoff_id,
    };
    if let Err(e) = write_json_atomic(&wb_dir, &format!("{unit_id}.json"), &intent) {
        return WritebackResponse::error(
            "state_write_failed",
            e,
            false,
            Some(unit_id),
            Some(kind),
            Some(resolved_target_str),
        );
    }

    match complete_writeback_intent(&state_root, &unit_id) {
        Ok(cleared_pending) => WritebackResponse {
            ok: true,
            retryable: false,
            unit_id: Some(unit_id),
            kind: Some(kind),
            target_path: Some(resolved_target_str),
            recorded_sha256: Some(observed.sha256),
            cleared_pending,
            error_code: None,
            detail: None,
        },
        Err(e) => WritebackResponse::error(
            "state_recovery_failed",
            e,
            false,
            Some(unit_id),
            Some(kind),
            Some(resolved_target_str),
        ),
    }
}
