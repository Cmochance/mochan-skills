//! Global rules mirror group reconciliation: cold-start seeding and incremental editing.

#![cfg(unix)]

pub use crate::global_delivery::{commit_global_sent_receipt, freeze_global_unknown};

use crate::config::{EffectiveGlobalGroup, UnitOutcome};
use crate::global_delivery::{
    adjudicate_global_pending, outcome_err, outcome_ok, phase0_recover_delivery,
};
use crate::global_intent::{
    attach_nonfatal_warning, execute_mirror_intent, mirror_target_to_bytes,
};
use crate::hash::sha256_hex;
use crate::path_guard::{
    LeafObservation, MAX_RULE_FILE_BYTES, ObservedFile, VerifiedDir, backup_original_file,
    observe_utf8_leaf,
};
use crate::state_store::{
    GlobalSyncState, MirrorIntent, MirrorIntentKind, TargetTrack, load_global_state,
    read_snapshot_optional, save_global_state, write_snapshot_atomic,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn observe_targets(targets: &[PathBuf]) -> Vec<(PathBuf, LeafObservation)> {
    targets
        .iter()
        .map(|p| (p.clone(), observe_utf8_leaf(p, MAX_RULE_FILE_BYTES)))
        .collect()
}

fn select_winner<'a>(
    candidates: &[(usize, &'a PathBuf, &'a ObservedFile)],
) -> (usize, &'a PathBuf, &'a ObservedFile) {
    let mut best = candidates[0];
    for &c in &candidates[1..] {
        let cmp_mtime = (c.2.mtime_sec, c.2.mtime_nsec).cmp(&(best.2.mtime_sec, best.2.mtime_nsec));
        if cmp_mtime == std::cmp::Ordering::Greater
            || (cmp_mtime == std::cmp::Ordering::Equal && c.0 < best.0)
        {
            best = c;
        }
    }
    best
}

pub fn reconcile_global_group(
    state_root: &VerifiedDir,
    state_dir: &Path,
    group: &EffectiveGlobalGroup,
    recipient: &str,
    manual_sync: bool,
) -> UnitOutcome {
    let mut state = match load_global_state(state_root) {
        Ok(s) => s,
        Err(e) => return outcome_err("error", "state_read_failed", e),
    };
    if let Err(e) = phase0_recover_delivery(state_root, &mut state) {
        return outcome_err("error", "state_recovery_failed", e);
    }

    let observed = observe_targets(&group.targets);

    if let Some(intent) = state.intent.clone() {
        match execute_mirror_intent(
            state_root,
            state_dir,
            group,
            recipient,
            manual_sync,
            &mut state,
            &intent,
            &observed,
        ) {
            Ok(Some(out)) => return out,
            Ok(None) => {}
            Err((code, detail)) => return outcome_err("error", code, detail),
        }
    }

    let observed = observe_targets(&group.targets);

    if state.delivered_sha256.is_none() && state.local_desired_sha256.is_none() {
        return handle_cold_start(
            state_root,
            state_dir,
            group,
            recipient,
            manual_sync,
            &mut state,
            &observed,
        );
    }

    handle_incremental(
        state_root,
        state_dir,
        group,
        recipient,
        manual_sync,
        &mut state,
        &observed,
    )
}

fn handle_cold_start(
    state_root: &VerifiedDir,
    state_dir: &Path,
    group: &EffectiveGlobalGroup,
    recipient: &str,
    manual_sync: bool,
    state: &mut GlobalSyncState,
    observed: &[(PathBuf, LeafObservation)],
) -> UnitOutcome {
    let mut non_empty: Vec<(usize, &PathBuf, &ObservedFile)> = Vec::new();
    let mut has_zero_byte = false;
    let mut rejected_err: Option<(&'static str, String)> = None;

    for (idx, (path, obs)) in observed.iter().enumerate() {
        match obs {
            LeafObservation::Valid(f) if f.size > 0 => non_empty.push((idx, path, f)),
            LeafObservation::Valid(_) => has_zero_byte = true,
            LeafObservation::Missing { .. } => {}
            LeafObservation::Rejected(code) => {
                if rejected_err.is_none() {
                    rejected_err = Some((code, format!("rejected target: {}", path.display())));
                }
            }
        }
    }

    if non_empty.is_empty() {
        if let Some((code, detail)) = rejected_err {
            return outcome_err("error", code, detail);
        }
        return outcome_ok("empty_unseeded");
    }
    if has_zero_byte {
        return outcome_err(
            "error",
            "transient_empty_file",
            "0-byte target during cold start",
        );
    }

    let (_, _, winner) = select_winner(&non_empty);
    let mut planned = BTreeMap::new();
    let mut completed = Vec::new();
    for (_, path, file) in &non_empty {
        let key = path.to_string_lossy().to_string();
        planned.insert(key.clone(), Some(file.sha256.clone()));
        if file.sha256 == winner.sha256 {
            state.targets.insert(
                key.clone(),
                TargetTrack {
                    last_known_sha256: winner.sha256.clone(),
                    last_mode: file.mode,
                },
            );
            completed.push(key);
        } else if let Err(e) =
            backup_original_file(state_root, "global", path, &file.bytes, file.mode)
        {
            return outcome_err("error", "backup_failed", e);
        }
    }
    for (path, obs) in observed {
        if matches!(
            obs,
            LeafObservation::Missing {
                parent_exists: true
            }
        ) {
            planned.insert(path.to_string_lossy().to_string(), None);
        }
    }

    let snaps = match state_root.open_or_create_private_child("snapshots") {
        Ok(d) => d,
        Err(e) => return outcome_err("error", "state_write_failed", e),
    };
    if let Err(e) = write_snapshot_atomic(&snaps, "global.intent.md", &winner.bytes) {
        return outcome_err("error", "state_write_failed", e);
    }
    let intent = MirrorIntent {
        target_sha256: winner.sha256.clone(),
        kind: MirrorIntentKind::Seed,
        planned_paths: planned,
        completed_paths: completed,
    };
    state.intent = Some(intent.clone());
    if let Err(e) = save_global_state(state_root, state) {
        return outcome_err("error", "state_write_failed", e);
    }

    match execute_mirror_intent(
        state_root,
        state_dir,
        group,
        recipient,
        manual_sync,
        state,
        &intent,
        observed,
    ) {
        Ok(Some(out)) => out,
        Ok(None) => outcome_err(
            "error",
            "race_detected_retry",
            "concurrent edit during seed",
        ),
        Err((code, detail)) => outcome_err("error", code, detail),
    }
}

fn handle_incremental(
    state_root: &VerifiedDir,
    state_dir: &Path,
    group: &EffectiveGlobalGroup,
    recipient: &str,
    manual_sync: bool,
    state: &mut GlobalSyncState,
    observed: &[(PathBuf, LeafObservation)],
) -> UnitOutcome {
    let snaps = match state_root.open_or_create_private_child("snapshots") {
        Ok(d) => d,
        Err(e) => return outcome_err("error", "state_read_failed", e),
    };
    let desired_text =
        match read_snapshot_optional(&snaps, "global.desired.md").and_then(|o| match o {
            Some(s) => Ok(Some(s)),
            None => read_snapshot_optional(&snaps, "global.delivered.md"),
        }) {
            Ok(Some(s)) => s,
            Ok(None) => {
                return outcome_err(
                    "error",
                    "state_corrupt",
                    "missing desired/delivered snapshot",
                );
            }
            Err(e) => return outcome_err("error", "state_read_failed", e),
        };
    let mirror_base_sha = state
        .local_desired_sha256
        .clone()
        .unwrap_or_else(|| sha256_hex(desired_text.as_bytes()));

    let mut newly_edited: Vec<(usize, &PathBuf, &ObservedFile)> = Vec::new();
    let mut stale_or_missing: Vec<usize> = Vec::new();
    let mut nonfatal_err: Option<(&'static str, String)> = None;

    for (idx, (path, obs)) in observed.iter().enumerate() {
        let key = path.to_string_lossy().to_string();
        match obs {
            LeafObservation::Rejected(code) => {
                if nonfatal_err.is_none() {
                    nonfatal_err = Some((code, format!("rejected target: {key}")));
                }
            }
            LeafObservation::Missing {
                parent_exists: false,
            } => {}
            LeafObservation::Missing {
                parent_exists: true,
            } => stale_or_missing.push(idx),
            LeafObservation::Valid(f) => {
                if f.size == 0 && !desired_text.is_empty() {
                    return outcome_err(
                        "error",
                        "transient_empty_file",
                        format!("0-byte file at {key}"),
                    );
                }
                if let Some(track) = state.targets.get(&key) {
                    if f.sha256 != track.last_known_sha256 {
                        newly_edited.push((idx, path, f));
                    } else if f.sha256 != mirror_base_sha {
                        stale_or_missing.push(idx);
                    }
                } else if f.sha256 == mirror_base_sha {
                    state.targets.insert(
                        key,
                        TargetTrack {
                            last_known_sha256: mirror_base_sha.clone(),
                            last_mode: f.mode,
                        },
                    );
                } else if nonfatal_err.is_none() {
                    nonfatal_err = Some((
                        "untracked_target_conflict",
                        format!("untracked non-empty file at {key}"),
                    ));
                }
            }
        }
    }

    if !newly_edited.is_empty() {
        let (_, _, winner) = select_winner(&newly_edited);
        for (_, path, f) in &newly_edited {
            if f.sha256 != winner.sha256
                && let Err(e) = backup_original_file(state_root, "global", path, &f.bytes, f.mode)
            {
                return outcome_err("error", "backup_failed", e);
            }
        }
        let mut planned = BTreeMap::new();
        for (path, obs) in observed {
            let key = path.to_string_lossy().to_string();
            match obs {
                LeafObservation::Valid(f) if state.targets.contains_key(&key) => {
                    planned.insert(key, Some(f.sha256.clone()));
                }
                LeafObservation::Missing {
                    parent_exists: true,
                } => {
                    planned.insert(key, None);
                }
                _ => {}
            }
        }
        if let Err(e) = write_snapshot_atomic(&snaps, "global.intent.md", &winner.bytes) {
            return outcome_err("error", "state_write_failed", e);
        }
        let intent = MirrorIntent {
            target_sha256: winner.sha256.clone(),
            kind: MirrorIntentKind::Edit,
            planned_paths: planned,
            completed_paths: Vec::new(),
        };
        state.intent = Some(intent.clone());
        if let Err(e) = save_global_state(state_root, state) {
            return outcome_err("error", "state_write_failed", e);
        }
        let mut out = match execute_mirror_intent(
            state_root,
            state_dir,
            group,
            recipient,
            manual_sync,
            state,
            &intent,
            observed,
        ) {
            Ok(Some(o)) => o,
            Ok(None) => outcome_err(
                "error",
                "race_detected_retry",
                "concurrent edit during mirror",
            ),
            Err((c, d)) => outcome_err("error", c, d),
        };
        if let Some((c, d)) = nonfatal_err {
            attach_nonfatal_warning(&mut out, c, d);
        }
        return out;
    }

    for idx in stale_or_missing {
        let (path, obs) = &observed[idx];
        if let Err(err) = mirror_target_to_bytes(
            path,
            obs,
            desired_text.as_bytes(),
            &mirror_base_sha,
            state,
            state_root,
            None,
        ) && nonfatal_err.is_none()
        {
            nonfatal_err = Some(err);
        }
    }
    if let Err(e) = save_global_state(state_root, state) {
        return outcome_err("error", "state_write_failed", e);
    }

    let mut out = match adjudicate_global_pending(
        state_root,
        state_dir,
        group,
        recipient,
        manual_sync,
        state,
        &desired_text,
        &mirror_base_sha,
    ) {
        Ok(o) => o,
        Err((c, d)) => outcome_err("error", c, d),
    };
    if let Some((c, d)) = nonfatal_err {
        attach_nonfatal_warning(&mut out, c, d);
    }
    out
}
