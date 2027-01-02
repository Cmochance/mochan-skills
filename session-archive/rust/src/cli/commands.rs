use std::path::PathBuf;

use crate::cli::{parse_source_opt, parse_u64, take_val};
use crate::cloud_drive::{LocalArchiveStore, build_archive_store};
use crate::config::{expand_path, load_config, resolve_config_path};
use crate::crypto_pack::load_passphrase;
use crate::fs_guard::ExclusiveLock;
use crate::index_sqlite::open_search_backend;
use crate::model::{ArchiveError, ArchiveStore, SourceKind, now_epoch_ms};
use crate::pipeline::{
    InPlaceRestoreOptions, RestoreOptions, run_doctor, run_restore_in_place_with_deps,
    run_restore_with_deps,
};
use crate::prune::{PruneOptions, RealProcessChecker, run_prune_with_deps};

pub(super) fn cmd_restore(args: &[String]) -> Result<String, ArchiveError> {
    let mut cfg_override: Option<PathBuf> = None;
    let mut passphrase_override: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut in_place = false;
    let mut no_re_evict = false;
    let mut verify_only = false;
    let mut json_out = false;
    let mut session_id: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => cfg_override = Some(PathBuf::from(take_val(args, &mut i, "--config")?)),
            "--passphrase-file" => {
                passphrase_override =
                    Some(expand_path(&take_val(args, &mut i, "--passphrase-file")?)?)
            }
            "--out" => out_dir = Some(expand_path(&take_val(args, &mut i, "--out")?)?),
            "--in-place" => in_place = true,
            "--no-re-evict" => no_re_evict = true,
            "--verify-only" => verify_only = true,
            "--json" => json_out = true,
            other if other.starts_with('-') => {
                return Err(ArchiveError::InvalidArgs(format!(
                    "unknown flag '{other}' for restore"
                )));
            }
            pos => {
                if session_id.is_none() {
                    session_id = Some(pos.to_string());
                } else {
                    return Err(ArchiveError::InvalidArgs(format!(
                        "unexpected positional argument '{pos}' for restore"
                    )));
                }
            }
        }
        i += 1;
    }

    if in_place && (out_dir.is_some() || verify_only || no_re_evict) {
        return Err(ArchiveError::InvalidArgs(
            "--in-place cannot be combined with --out, --verify-only, or --no-re-evict".to_string(),
        ));
    }

    let sid = session_id.ok_or_else(|| {
        ArchiveError::InvalidArgs("restore requires a <session-id> argument".to_string())
    })?;
    let cfg = load_config(&resolve_config_path(cfg_override.as_deref())?)?;
    let _lock = if in_place {
        Some(ExclusiveLock::try_acquire(&cfg.lock_file_path()?)?)
    } else {
        None
    };
    let passphrase_path = match passphrase_override {
        Some(ref p) => p.clone(),
        None => cfg.passphrase_file_path()?,
    };
    let credential = load_passphrase(&passphrase_path)?;
    let mut backend = open_search_backend(&cfg)?;
    let detail = backend
        .get_session(&sid, None, 1)?
        .ok_or_else(|| ArchiveError::SessionNotFound(format!("session '{sid}' not found")))?;

    let store: Box<dyn ArchiveStore> = if detail.record.archive_store_kind == "local" {
        let local_store = LocalArchiveStore::new(cfg.local_archive_dir_path()?);
        let primary_store = LocalArchiveStore::new(cfg.archive_dir_path()?);
        if local_store
            .root_id()
            .is_ok_and(|rid| rid == detail.record.archive_root_id)
        {
            Box::new(local_store)
        } else if primary_store
            .root_id()
            .is_ok_and(|rid| rid == detail.record.archive_root_id)
        {
            Box::new(primary_store)
        } else if local_store
            .archive_dir()
            .join(&detail.record.archive_rel_key)
            .is_file()
        {
            Box::new(local_store)
        } else {
            Box::new(primary_store)
        }
    } else {
        build_archive_store(&cfg, false, false, None)?
    };

    let rep = if in_place {
        let checker = RealProcessChecker;
        run_restore_in_place_with_deps(
            &cfg,
            &InPlaceRestoreOptions {
                session_id: sid,
                passphrase_file: passphrase_override,
                no_re_evict,
                now_ms: now_epoch_ms(),
            },
            backend.as_mut(),
            store.as_ref(),
            &credential,
            &checker,
        )?
    } else {
        run_restore_with_deps(
            &cfg,
            &RestoreOptions {
                session_id: sid,
                passphrase_file: passphrase_override,
                out_dir,
                no_re_evict,
                verify_only,
            },
            backend.as_ref(),
            store.as_ref(),
            &credential,
        )?
    };

    if json_out {
        Ok(serde_json::to_string_pretty(&rep).unwrap_or_default())
    } else if rep.verify_only {
        Ok(format!(
            "[{}] verified {} (files={}, media={}, unpacked={}B)",
            rep.trust, rep.session_id, rep.file_count, rep.media_count, rep.unpacked_bytes
        ))
    } else if rep.in_place {
        Ok(format!(
            "[{}] restored in-place {} -> {} (files={}, media={}, re_evicted={})",
            rep.trust,
            rep.session_id,
            rep.out_dir.as_deref().unwrap_or(""),
            rep.file_count,
            rep.media_count,
            rep.re_evicted
        ))
    } else {
        Ok(format!(
            "[{}] restored {} -> {} (files={}, media={})",
            rep.trust,
            rep.session_id,
            rep.out_dir.as_deref().unwrap_or(""),
            rep.file_count,
            rep.media_count
        ))
    }
}

pub(super) fn cmd_prune(args: &[String]) -> Result<String, ArchiveError> {
    let mut cfg_override: Option<PathBuf> = None;
    let mut older_than_days: Option<u64> = None;
    let mut source_filter: Option<SourceKind> = None;
    let mut allow_recent = false;
    let mut apply = false;
    let mut json_out = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => cfg_override = Some(PathBuf::from(take_val(args, &mut i, "--config")?)),
            "--older-than" => {
                older_than_days = Some(parse_u64(
                    &take_val(args, &mut i, "--older-than")?,
                    "--older-than",
                )?)
            }
            "--source" => {
                let raw = take_val(args, &mut i, "--source")?;
                if raw == "codex" {
                    return Err(ArchiveError::InvalidArgs(
                        "prune does not accept --source codex (expected all|orca|agy-cli)"
                            .to_string(),
                    ));
                }
                source_filter = parse_source_opt(&raw)?;
            }
            "--allow-recent" => allow_recent = true,
            "--apply" => apply = true,
            "--json" => json_out = true,
            other => {
                return Err(ArchiveError::InvalidArgs(format!(
                    "unknown flag '{other}' for prune"
                )));
            }
        }
        i += 1;
    }

    let cfg = load_config(&resolve_config_path(cfg_override.as_deref())?)?;
    let _lock = if apply {
        Some(ExclusiveLock::try_acquire(&cfg.lock_file_path()?)?)
    } else {
        None
    };
    let credential = load_passphrase(&cfg.passphrase_file_path()?)?;
    let store = build_archive_store(&cfg, false, false, None)?;
    let mut backend = open_search_backend(&cfg)?;
    let checker = RealProcessChecker;

    let rep = run_prune_with_deps(
        &cfg,
        &PruneOptions {
            older_than_days,
            source_filter,
            allow_recent,
            apply,
            now_ms: now_epoch_ms(),
        },
        backend.as_mut(),
        store.as_ref(),
        &credential,
        &checker,
    )?;

    if json_out {
        Ok(serde_json::to_string_pretty(&rep).unwrap_or_default())
    } else {
        let mut lines = vec![format!(
            "prune (dry_run={}): evaluated={} eligible={} pruned={} skipped={} reclaimed={}B",
            rep.dry_run, rep.evaluated, rep.eligible, rep.pruned, rep.skipped, rep.reclaimed_bytes
        )];
        for item in &rep.items {
            lines.push(format!(
                "- {} [{}] {}{}",
                item.session_id,
                item.action,
                item.skip_reason
                    .as_deref()
                    .map(|r| format!("reason={r} | "))
                    .unwrap_or_default(),
                item.continuity_note
            ));
        }
        Ok(lines.join("\n"))
    }
}

pub(super) fn cmd_status(args: &[String]) -> Result<String, ArchiveError> {
    let mut cfg_override: Option<PathBuf> = None;
    let mut json_out = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => cfg_override = Some(PathBuf::from(take_val(args, &mut i, "--config")?)),
            "--json" => json_out = true,
            other => {
                return Err(ArchiveError::InvalidArgs(format!(
                    "unknown flag '{other}' for status"
                )));
            }
        }
        i += 1;
    }
    let cfg = load_config(&resolve_config_path(cfg_override.as_deref())?)?;
    let backend = open_search_backend(&cfg)?;
    let stats = backend.stats()?;
    if json_out {
        Ok(serde_json::to_string_pretty(&stats).unwrap_or_default())
    } else {
        Ok(format!(
            "sessions={} (full={} summary_only={} incomplete={}) lifecycle=(archived={} pending={} pruned={}) chunks={} archive_bytes={} reclaimed_bytes={}",
            stats.total_sessions,
            stats.full_sessions,
            stats.summary_only_sessions,
            stats.incomplete_capped_sessions,
            stats.archived_sessions,
            stats.prune_pending_sessions,
            stats.pruned_sessions,
            stats.total_chunks,
            stats.total_archive_bytes,
            stats.reclaimed_local_bytes
        ))
    }
}

pub(super) fn cmd_doctor(args: &[String]) -> Result<String, ArchiveError> {
    let mut cfg_override: Option<PathBuf> = None;
    let mut json_out = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => cfg_override = Some(PathBuf::from(take_val(args, &mut i, "--config")?)),
            "--json" => json_out = true,
            other => {
                return Err(ArchiveError::InvalidArgs(format!(
                    "unknown flag '{other}' for doctor"
                )));
            }
        }
        i += 1;
    }
    let cfg = load_config(&resolve_config_path(cfg_override.as_deref())?)?;
    let rep = run_doctor(&cfg)?;
    if json_out {
        Ok(serde_json::to_string_pretty(&rep).unwrap_or_default())
    } else {
        let mut lines = vec![format!("doctor ok={}", rep.ok)];
        for c in &rep.checks {
            lines.push(format!(
                "- [{}] {}: {}",
                if c.ok { "OK" } else { "FAIL" },
                c.name,
                c.detail
            ));
        }
        Ok(lines.join("\n"))
    }
}
