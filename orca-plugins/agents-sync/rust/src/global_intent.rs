//! Global group target mirror writes and `MirrorIntent` crash continuation.

#![cfg(unix)]

use crate::config::{EffectiveGlobalGroup, UnitOutcome};
use crate::global_delivery::{adjudicate_global_pending, outcome_ok};
use crate::path_guard::{
    CreateResult, LeafObservation, MAX_RULE_FILE_BYTES, SwapResult, VerifiedDir,
    backup_original_file, create_missing_mirror_no_clobber, observe_utf8_leaf,
    swap_existing_mirror_preserve_mode,
};
use crate::state_store::{
    GlobalSyncState, MirrorIntent, MirrorIntentKind, TargetTrack, read_snapshot_optional,
    save_global_state, write_snapshot_atomic,
};
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::path::{Path, PathBuf};

pub(crate) fn attach_nonfatal_warning(out: &mut UnitOutcome, code: &str, detail: String) {
    if out.ok {
        out.ok = false;
        out.error_code = Some(code.to_string());
        out.detail = Some(detail);
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn mirror_target_to_bytes(
    path: &Path,
    obs: &LeafObservation,
    target_bytes: &[u8],
    target_sha: &str,
    state: &mut GlobalSyncState,
    state_root: &VerifiedDir,
    planned_paths: Option<&BTreeMap<String, Option<String>>>,
) -> Result<(), (&'static str, String)> {
    let key = path.to_string_lossy().to_string();
    match obs {
        LeafObservation::Rejected(code) => Err((code, format!("target rejected: {key}"))),
        LeafObservation::Missing {
            parent_exists: false,
        } => Ok(()),
        LeafObservation::Missing {
            parent_exists: true,
        } => match create_missing_mirror_no_clobber(path, target_bytes)
            .map_err(|e| ("mirror_write_failed", e))?
        {
            CreateResult::Created { mode } => {
                state.targets.insert(
                    key,
                    TargetTrack {
                        last_known_sha256: target_sha.to_string(),
                        last_mode: mode,
                    },
                );
                Ok(())
            }
            CreateResult::AlreadyExists => match state.targets.entry(key.clone()) {
                Entry::Occupied(_) => {
                    if let LeafObservation::Valid(f) = observe_utf8_leaf(path, MAX_RULE_FILE_BYTES)
                    {
                        let _ = backup_original_file(state_root, "global", path, &f.bytes, f.mode);
                    }
                    Err(("race_detected_retry", format!("concurrent create at {key}")))
                }
                Entry::Vacant(vac) => match observe_utf8_leaf(path, MAX_RULE_FILE_BYTES) {
                    LeafObservation::Valid(f) if f.sha256 == target_sha => {
                        vac.insert(TargetTrack {
                            last_known_sha256: target_sha.to_string(),
                            last_mode: f.mode,
                        });
                        Ok(())
                    }
                    LeafObservation::Valid(f) if f.size == 0 => {
                        Err(("transient_empty_file", format!("empty file at {key}")))
                    }
                    LeafObservation::Valid(_) => Err((
                        "untracked_target_conflict",
                        format!("untracked non-empty file at {key}"),
                    )),
                    LeafObservation::Rejected(c) => Err((c, format!("rejected at {key}"))),
                    LeafObservation::Missing { .. } => {
                        Err(("race_detected_retry", format!("vanished at {key}")))
                    }
                },
            },
        },
        LeafObservation::Valid(file) => {
            if file.sha256 == target_sha {
                state.targets.insert(
                    key,
                    TargetTrack {
                        last_known_sha256: target_sha.to_string(),
                        last_mode: file.mode,
                    },
                );
                return Ok(());
            }
            if !state.targets.contains_key(&key)
                && !planned_paths.is_some_and(|p| p.contains_key(&key))
            {
                return Err((
                    "untracked_target_conflict",
                    format!("untracked non-empty file at {key}"),
                ));
            }
            match swap_existing_mirror_preserve_mode(
                path,
                &file.sha256,
                file.mode,
                target_bytes,
                state_root,
                "global",
            )
            .map_err(|e| ("mirror_write_failed", e))?
            {
                SwapResult::Swapped => {
                    state.targets.insert(
                        key,
                        TargetTrack {
                            last_known_sha256: target_sha.to_string(),
                            last_mode: file.mode,
                        },
                    );
                    Ok(())
                }
                SwapResult::RaceRestored => Err((
                    "race_detected_retry",
                    format!("concurrent edit restored at {key}"),
                )),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_mirror_intent(
    state_root: &VerifiedDir,
    state_dir: &Path,
    group: &EffectiveGlobalGroup,
    recipient: &str,
    unit_manual: bool,
    state: &mut GlobalSyncState,
    intent: &MirrorIntent,
    observed: &[(PathBuf, LeafObservation)],
) -> Result<Option<UnitOutcome>, (&'static str, String)> {
    let snaps = state_root
        .open_or_create_private_child("snapshots")
        .map_err(|e| ("state_read_failed", e))?;
    let intent_text = read_snapshot_optional(&snaps, "global.intent.md")
        .map_err(|e| ("state_read_failed", e))?
        .ok_or(("state_corrupt", "missing global.intent.md".to_string()))?;
    let intent_bytes = intent_text.as_bytes();
    let target_sha = intent.target_sha256.clone();

    let mut external_edit_c = false;
    for (path, obs) in observed {
        if let LeafObservation::Valid(f) = obs {
            if f.size == 0 && !intent_bytes.is_empty() {
                return Err((
                    "transient_empty_file",
                    format!("0-byte file at {}", path.display()),
                ));
            }
            let key = path.to_string_lossy().to_string();
            let planned_entry = intent.planned_paths.get(&key);
            let known = state
                .targets
                .get(&key)
                .map(|t| t.last_known_sha256.as_str());
            if planned_entry.is_none() && known.is_none() {
                continue;
            }
            let planned = planned_entry.and_then(|o| o.as_deref());
            if f.sha256 != target_sha
                && Some(f.sha256.as_str()) != planned
                && Some(f.sha256.as_str()) != known
            {
                external_edit_c = true;
            }
        }
    }

    if external_edit_c {
        backup_original_file(
            state_root,
            "global",
            Path::new("global.intent.md"),
            intent_bytes,
            0o600,
        )
        .map_err(|e| ("backup_failed", e))?;
        for (path, obs) in observed {
            if let LeafObservation::Valid(f) = obs
                && f.sha256 == target_sha
            {
                state.targets.insert(
                    path.to_string_lossy().to_string(),
                    TargetTrack {
                        last_known_sha256: target_sha.clone(),
                        last_mode: f.mode,
                    },
                );
            }
        }
        write_snapshot_atomic(&snaps, "global.desired.md", intent_bytes)
            .map_err(|e| ("state_write_failed", e))?;
        state.local_desired_sha256 = Some(target_sha.clone());
        if intent.kind == MirrorIntentKind::Seed && state.delivered_sha256.is_none() {
            write_snapshot_atomic(&snaps, "global.delivered.md", intent_bytes)
                .map_err(|e| ("state_write_failed", e))?;
            state.delivered_sha256 = Some(target_sha);
        }
        state.intent = None;
        save_global_state(state_root, state).map_err(|e| ("state_write_failed", e))?;
        return Ok(None);
    }

    let mut first_nonfatal_err: Option<(&'static str, String)> = None;
    for (path, obs) in observed {
        match obs {
            LeafObservation::Rejected(code) => {
                if first_nonfatal_err.is_none() {
                    first_nonfatal_err =
                        Some((code, format!("target rejected: {}", path.display())));
                }
                continue;
            }
            LeafObservation::Valid(f) if f.size == 0 && !intent_bytes.is_empty() => {
                return Err((
                    "transient_empty_file",
                    format!("0-byte file at {}", path.display()),
                ));
            }
            _ => {}
        }
        if let Err(err) = mirror_target_to_bytes(
            path,
            obs,
            intent_bytes,
            &target_sha,
            state,
            state_root,
            Some(&intent.planned_paths),
        ) {
            if matches!(
                err.0,
                "untracked_target_conflict" | "symlink_or_not_dir" | "symlink_leaf"
            ) {
                if first_nonfatal_err.is_none() {
                    first_nonfatal_err = Some(err);
                }
            } else {
                save_global_state(state_root, state).map_err(|e| ("state_write_failed", e))?;
                return Err(err);
            }
        }
    }

    write_snapshot_atomic(&snaps, "global.desired.md", intent_bytes)
        .map_err(|e| ("state_write_failed", e))?;
    state.local_desired_sha256 = Some(target_sha.clone());

    let mut final_outcome = if intent.kind == MirrorIntentKind::Seed {
        write_snapshot_atomic(&snaps, "global.delivered.md", intent_bytes)
            .map_err(|e| ("state_write_failed", e))?;
        state.delivered_sha256 = Some(target_sha);
        outcome_ok("seeded")
    } else {
        adjudicate_global_pending(
            state_root,
            state_dir,
            group,
            recipient,
            unit_manual,
            state,
            &intent_text,
            &target_sha,
        )?
    };

    state.intent = None;
    save_global_state(state_root, state).map_err(|e| ("state_write_failed", e))?;
    if let Some((code, detail)) = first_nonfatal_err {
        attach_nonfatal_warning(&mut final_outcome, code, detail);
    }
    Ok(Some(final_outcome))
}
