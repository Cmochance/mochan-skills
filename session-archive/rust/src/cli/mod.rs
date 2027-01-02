mod commands;

use std::io::{self, Read};
use std::path::PathBuf;

use serde_json::json;

use crate::cloud_drive::build_archive_store;
use crate::config::{
    MAX_UPLOAD_BATCH_SIZE, expand_path, init_config, load_config, resolve_config_path,
};
use crate::crypto_pack::{init_passphrase, load_passphrase};
use crate::fs_guard::{ExclusiveLock, parent_dir_or_cwd};
use crate::index_sqlite::open_search_backend;
use crate::model::{
    ArchiveError, DEFAULT_SHOW_CHUNKS, MAX_SHOW_CHUNKS, SearchQuery, SourceKind, TRUST_LABEL,
    now_epoch_ms,
};
use crate::pipeline::{SyncOptions, run_sync_with_deps};
use crate::source_local::parse_iso8601_utc_ms;

use commands::{cmd_doctor, cmd_prune, cmd_restore, cmd_status};

const HELP_TEXT: &str = "\
session-archive - Multi-agent cold/warm session archiver, encrypted cloud sync & FTS5 search

USAGE:
  session-archive <COMMAND> [OPTIONS]

COMMANDS:
  init-passphrase  Write passphrase template or store custom passphrase from --stdin (0600)
  init-config      Write template config.local.json (0600)
  sync             Extract, redact, encrypt, upload/evict, and index sessions
  search           Full-text search indexed sessions (CJK + English + code; --substring, -- <literal>)
  show             Show indexed session metadata and bounded chunks
  restore          Fetch, decrypt, verify, and restore an archived session (--out | --in-place | --verify-only)
  prune            Evaluate 6 safety gates and prune closed local session dirs (default dry-run)
  status           Display archive & index statistics
  doctor           Verify passphrase, File Provider streaming mount, backend, and sources

GLOBAL OPTIONS:
  --config <path>  Override config path (default ~/.config/session-archive/config.local.json)
  --json           Emit machine-readable JSON
  --help, -h       Print help
";

pub(super) fn take_val(args: &[String], i: &mut usize, flag: &str) -> Result<String, ArchiveError> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| ArchiveError::InvalidArgs(format!("missing value for {flag}")))
}

pub(super) fn parse_u64(raw: &str, flag: &str) -> Result<u64, ArchiveError> {
    raw.parse::<u64>()
        .map_err(|_| ArchiveError::InvalidArgs(format!("invalid integer for {flag}: '{raw}'")))
}

pub(super) fn parse_usize(raw: &str, flag: &str) -> Result<usize, ArchiveError> {
    raw.parse::<usize>()
        .map_err(|_| ArchiveError::InvalidArgs(format!("invalid integer for {flag}: '{raw}'")))
}

pub(super) fn parse_source_opt(raw: &str) -> Result<Option<SourceKind>, ArchiveError> {
    if raw == "all" {
        Ok(None)
    } else {
        Ok(Some(SourceKind::parse(raw)?))
    }
}

fn parse_since_ms(raw: &str, now_ms: i64) -> Result<i64, ArchiveError> {
    if let Ok(days) = raw.parse::<u64>() {
        return Ok(now_ms.saturating_sub((days as i64).saturating_mul(86_400_000)));
    }
    let iso = format!("{raw}T00:00:00Z");
    parse_iso8601_utc_ms(&iso).ok_or_else(|| {
        ArchiveError::InvalidArgs(format!(
            "invalid --since '{raw}' (expected <days> or YYYY-MM-DD)"
        ))
    })
}

pub fn run_cli(args: &[String]) -> Result<String, ArchiveError> {
    if args.is_empty() || matches!(args[0].as_str(), "--help" | "-h" | "help") {
        return Ok(HELP_TEXT.to_string());
    }
    if matches!(args[0].as_str(), "--version" | "-V") {
        return Ok(format!("session-archive {}", env!("CARGO_PKG_VERSION")));
    }

    let sub = args[0].as_str();
    let rest = &args[1..];
    let has_help = if sub == "search" {
        rest.iter()
            .take_while(|a| a.as_str() != "--")
            .any(|a| a == "--help" || a == "-h")
    } else {
        rest.iter().any(|a| a == "--help" || a == "-h")
    };
    if has_help {
        return Ok(HELP_TEXT.to_string());
    }

    match sub {
        "init-passphrase" => cmd_init_passphrase(rest),
        "init-config" => cmd_init_config(rest),
        "sync" => cmd_sync(rest),
        "search" => cmd_search(rest),
        "show" => cmd_show(rest),
        "restore" => cmd_restore(rest),
        "prune" => cmd_prune(rest),
        "status" => cmd_status(rest),
        "doctor" => cmd_doctor(rest),
        other => Err(ArchiveError::InvalidArgs(format!(
            "unknown subcommand '{other}'; run `session-archive --help`"
        ))),
    }
}

fn cmd_init_passphrase(args: &[String]) -> Result<String, ArchiveError> {
    let mut cfg_override: Option<PathBuf> = None;
    let mut passphrase_override: Option<PathBuf> = None;
    let mut read_stdin = false;
    let mut force = false;
    let mut json_out = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => cfg_override = Some(PathBuf::from(take_val(args, &mut i, "--config")?)),
            "--passphrase-file" => {
                passphrase_override =
                    Some(expand_path(&take_val(args, &mut i, "--passphrase-file")?)?)
            }
            "--stdin" => read_stdin = true,
            "--force" => force = true,
            "--json" => json_out = true,
            other => {
                return Err(ArchiveError::InvalidArgs(format!(
                    "unknown flag '{other}' for init-passphrase"
                )));
            }
        }
        i += 1;
    }

    let cfg_path = resolve_config_path(cfg_override.as_deref())?;
    let loaded_cfg = if cfg_override.is_some() || cfg_path.exists() {
        Some(load_config(&cfg_path)?)
    } else {
        None
    };
    let passphrase_path = match passphrase_override {
        Some(p) => p,
        None => match &loaded_cfg {
            Some(c) => c.passphrase_file_path()?,
            None => expand_path("~/.config/session-archive/passphrase.local.txt")?,
        },
    };

    let stdin_passphrase = if read_stdin {
        let mut buf = Vec::new();
        io::stdin()
            .take(64 * 1024 + 1)
            .read_to_end(&mut buf)
            .map_err(|e| ArchiveError::RuntimeIo(format!("failed reading stdin: {e}")))?;
        if buf.len() > 64 * 1024 {
            return Err(ArchiveError::InvalidConfig(
                "stdin passphrase exceeds 64 KiB".to_string(),
            ));
        }
        let s = String::from_utf8(buf).map_err(|_| {
            ArchiveError::InvalidConfig("stdin passphrase must be valid UTF-8".to_string())
        })?;
        Some(s)
    } else {
        None
    };

    let _lock = if force {
        let lock_path = match &loaded_cfg {
            Some(c) => c.lock_file_path()?,
            None => parent_dir_or_cwd(&passphrase_path)?.join("archive.lock"),
        };
        Some(ExclusiveLock::try_acquire(&lock_path)?)
    } else {
        None
    };

    let receipt = init_passphrase(&passphrase_path, stdin_passphrase.as_deref(), force)?;
    if json_out {
        Ok(serde_json::to_string_pretty(&receipt).unwrap_or_default())
    } else if receipt.is_template {
        Ok(format!(
            "wrote passphrase template to {} (edit it and replace REPLACE_WITH_YOUR_PASSPHRASE)",
            receipt.passphrase_file
        ))
    } else {
        Ok(format!(
            "initialized passphrase file at {}\ncredential_id: {}",
            receipt.passphrase_file,
            receipt.credential_id.as_deref().unwrap_or("")
        ))
    }
}

fn cmd_init_config(args: &[String]) -> Result<String, ArchiveError> {
    let mut cfg_override: Option<PathBuf> = None;
    let mut force = false;
    let mut json_out = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => cfg_override = Some(PathBuf::from(take_val(args, &mut i, "--config")?)),
            "--force" => force = true,
            "--json" => json_out = true,
            other => {
                return Err(ArchiveError::InvalidArgs(format!(
                    "unknown flag '{other}' for init-config"
                )));
            }
        }
        i += 1;
    }
    let cfg_path = resolve_config_path(cfg_override.as_deref())?;
    init_config(&cfg_path, force)?;
    if json_out {
        Ok(json!({
            "ok": true,
            "config_path": cfg_path.to_string_lossy(),
            "overwritten": force,
        })
        .to_string())
    } else {
        Ok(format!("wrote config template to {}", cfg_path.display()))
    }
}

fn cmd_sync(args: &[String]) -> Result<String, ArchiveError> {
    let mut cfg_override: Option<PathBuf> = None;
    let mut source: Option<SourceKind> = None;
    let mut session: Option<String> = None;
    let mut older_than_days: Option<u64> = None;
    let mut include_open = false;
    let mut no_cloud = false;
    let mut no_evict = false;
    let mut upload_timeout_secs: Option<u64> = None;
    let mut upload_batch_size: Option<usize> = None;
    let mut limit: Option<usize> = None;
    let mut dry_run = false;
    let mut json_out = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => cfg_override = Some(PathBuf::from(take_val(args, &mut i, "--config")?)),
            "--source" => source = parse_source_opt(&take_val(args, &mut i, "--source")?)?,
            "--session" => session = Some(take_val(args, &mut i, "--session")?),
            "--older-than" => {
                older_than_days = Some(parse_u64(
                    &take_val(args, &mut i, "--older-than")?,
                    "--older-than",
                )?)
            }
            "--include-open" => include_open = true,
            "--no-cloud" => no_cloud = true,
            "--no-evict" => no_evict = true,
            "--upload-timeout-secs" => {
                upload_timeout_secs = Some(parse_u64(
                    &take_val(args, &mut i, "--upload-timeout-secs")?,
                    "--upload-timeout-secs",
                )?)
            }
            "--upload-batch-size" => {
                let n = parse_usize(
                    &take_val(args, &mut i, "--upload-batch-size")?,
                    "--upload-batch-size",
                )?;
                if !(1..=MAX_UPLOAD_BATCH_SIZE).contains(&n) {
                    return Err(ArchiveError::InvalidArgs(format!(
                        "--upload-batch-size {n} out of range 1..={MAX_UPLOAD_BATCH_SIZE}"
                    )));
                }
                upload_batch_size = Some(n);
            }
            "--limit" => limit = Some(parse_usize(&take_val(args, &mut i, "--limit")?, "--limit")?),
            "--dry-run" => dry_run = true,
            "--json" => json_out = true,
            other => {
                return Err(ArchiveError::InvalidArgs(format!(
                    "unknown flag '{other}' for sync"
                )));
            }
        }
        i += 1;
    }

    let cfg_path = resolve_config_path(cfg_override.as_deref())?;
    let cfg = load_config(&cfg_path)?;
    let _lock = if !dry_run {
        Some(ExclusiveLock::try_acquire(&cfg.lock_file_path()?)?)
    } else {
        None
    };
    let credential = load_passphrase(&cfg.passphrase_file_path()?)?;
    let store = build_archive_store(&cfg, no_cloud, no_evict, upload_timeout_secs)?;
    let mut backend = open_search_backend(&cfg)?;

    let rep = run_sync_with_deps(
        &cfg,
        &SyncOptions {
            source,
            session,
            older_than_days,
            include_open,
            no_cloud,
            no_evict,
            upload_timeout_secs,
            upload_batch_size,
            limit,
            dry_run,
            now_ms: now_epoch_ms(),
        },
        backend.as_mut(),
        store.as_ref(),
        &credential,
    )?;

    if json_out {
        Ok(serde_json::to_string_pretty(&rep).unwrap_or_default())
    } else {
        Ok(format!(
            "sync complete (dry_run={}): synced={} unchanged={} summary_refreshed={} skipped={}",
            rep.dry_run, rep.synced, rep.unchanged, rep.summary_refreshed, rep.skipped
        ))
    }
}

fn cmd_search(args: &[String]) -> Result<String, ArchiveError> {
    let mut cfg_override: Option<PathBuf> = None;
    let mut query_parts: Vec<String> = Vec::new();
    let mut provider: Option<String> = None;
    let mut source: Option<SourceKind> = None;
    let mut workspace: Option<String> = None;
    let mut kind: Option<String> = None;
    let mut since_raw: Option<String> = None;
    let mut limit = 20usize;
    let mut substring = false;
    let mut json_out = false;
    let mut literal_only = false;

    let mut i = 0;
    while i < args.len() {
        if literal_only {
            query_parts.push(args[i].clone());
            i += 1;
            continue;
        }
        match args[i].as_str() {
            "--" => literal_only = true,
            "--config" => cfg_override = Some(PathBuf::from(take_val(args, &mut i, "--config")?)),
            "--provider" => provider = Some(take_val(args, &mut i, "--provider")?),
            "--source" => source = parse_source_opt(&take_val(args, &mut i, "--source")?)?,
            "--workspace" => workspace = Some(take_val(args, &mut i, "--workspace")?),
            "--kind" => kind = Some(take_val(args, &mut i, "--kind")?),
            "--since" => since_raw = Some(take_val(args, &mut i, "--since")?),
            "--limit" => limit = parse_usize(&take_val(args, &mut i, "--limit")?, "--limit")?,
            "--substring" => substring = true,
            "--json" => json_out = true,
            other if other.starts_with('-') => {
                return Err(ArchiveError::InvalidArgs(format!(
                    "unknown flag '{other}' for search"
                )));
            }
            pos => query_parts.push(pos.to_string()),
        }
        i += 1;
    }

    let query_text = query_parts.join(" ");
    if query_text.trim().is_empty() {
        return Err(ArchiveError::InvalidArgs(
            "search requires a <query> argument".to_string(),
        ));
    }
    let since_ms = match since_raw {
        Some(r) => Some(parse_since_ms(&r, now_epoch_ms())?),
        None => None,
    };

    let cfg = load_config(&resolve_config_path(cfg_override.as_deref())?)?;
    let backend = open_search_backend(&cfg)?;
    let hits = backend.search(&SearchQuery {
        query: query_text,
        provider,
        source,
        workspace,
        kind,
        since_ms,
        limit,
        substring,
    })?;

    if json_out {
        Ok(serde_json::to_string_pretty(&json!({
            "trust": TRUST_LABEL,
            "count": hits.len(),
            "hits": hits,
        }))
        .unwrap_or_default())
    } else if hits.is_empty() {
        Ok("no matching sessions found".to_string())
    } else {
        let mut lines = vec![format!("[{TRUST_LABEL}] {} hit(s):", hits.len())];
        for h in &hits {
            lines.push(format!(
                "- {} [{}|{}] {} :: {}",
                h.session_id, h.provider, h.kind, h.title, h.snippet
            ));
        }
        Ok(lines.join("\n"))
    }
}

fn cmd_show(args: &[String]) -> Result<String, ArchiveError> {
    let mut cfg_override: Option<PathBuf> = None;
    let mut session_id: Option<String> = None;
    let mut max_chunks = DEFAULT_SHOW_CHUNKS;
    let mut kind: Option<String> = None;
    let mut json_out = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => cfg_override = Some(PathBuf::from(take_val(args, &mut i, "--config")?)),
            "--max-chunks" => {
                max_chunks = parse_usize(&take_val(args, &mut i, "--max-chunks")?, "--max-chunks")?
            }
            "--kind" => kind = Some(take_val(args, &mut i, "--kind")?),
            "--json" => json_out = true,
            other if other.starts_with('-') => {
                return Err(ArchiveError::InvalidArgs(format!(
                    "unknown flag '{other}' for show"
                )));
            }
            pos => {
                if session_id.is_none() {
                    session_id = Some(pos.to_string());
                } else {
                    return Err(ArchiveError::InvalidArgs(format!(
                        "unexpected positional argument '{pos}' for show"
                    )));
                }
            }
        }
        i += 1;
    }

    if !(1..=MAX_SHOW_CHUNKS).contains(&max_chunks) {
        return Err(ArchiveError::InvalidArgs(format!(
            "--max-chunks {max_chunks} out of valid range 1..={MAX_SHOW_CHUNKS}"
        )));
    }
    let sid = session_id.ok_or_else(|| {
        ArchiveError::InvalidArgs("show requires a <session-id> argument".to_string())
    })?;
    let cfg = load_config(&resolve_config_path(cfg_override.as_deref())?)?;
    let backend = open_search_backend(&cfg)?;
    let detail = backend
        .get_session(&sid, kind.as_deref(), max_chunks)?
        .ok_or_else(|| ArchiveError::SessionNotFound(format!("session '{sid}' not found")))?;

    if json_out {
        Ok(serde_json::to_string_pretty(&json!({
            "trust": TRUST_LABEL,
            "session": detail,
        }))
        .unwrap_or_default())
    } else {
        let mut lines = vec![format!(
            "[{TRUST_LABEL}] {} ({}, {}, {}) chunks={}/{}{}",
            detail.record.session_id,
            detail.record.provider,
            detail.record.completeness.as_str(),
            detail.record.lifecycle_state.as_str(),
            detail.returned_chunk_count,
            detail.total_chunk_count,
            if detail.truncated { " [truncated]" } else { "" }
        )];
        for ch in &detail.chunks {
            lines.push(format!("[#{} {}|{}] {}", ch.seq, ch.kind, ch.role, ch.text));
        }
        Ok(lines.join("\n"))
    }
}
