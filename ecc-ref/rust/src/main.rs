use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use ecc_ref::config::{init_local_config, load_config};
use ecc_ref::indexer::build_index;
use ecc_ref::query::{
    FindOptions, find_by_id, format_find_output, format_show_output, format_status_output,
    load_index_entries, search_entries,
};
use ecc_ref::sync::{format_sync_output, sync_sources};

const USAGE: &str = "\
ecc-ref — Multi-source offline reference atlas CLI (L0 llms.txt -> L1 find -> L2 show)

Usage:
  ecc-ref status [--config <path>] [--json]
  ecc-ref index [--source <id>] [--config <path>] [--json]
  ecc-ref find [keywords...] [--kind <k>] [--compat <c>] [--source <s>] [--unmapped] [--limit <n>] [--config <path>] [--json]
  ecc-ref show <id> [--config <path>] [--json]
  ecc-ref sync [--source <id>] [--dry-run] [--config <path>] [--json]
  ecc-ref init-config [--dir <path>]

Kinds:   skill | hook | script | rule | command | agent-checklist | design-doc
Compat:  direct | adapt-rust | checklist-only | claude-only
";

fn main() -> ExitCode {
    match run() {
        Ok(out) => {
            if !out.is_empty() {
                print!("{out}");
                if !out.ends_with('\n') {
                    println!();
                }
            }
            ExitCode::SUCCESS
        }
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<String, String> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        return Ok(USAGE.to_string());
    }
    if matches!(args[0].as_str(), "-V" | "--version") {
        return Ok(format!("ecc-ref {}\n", env!("CARGO_PKG_VERSION")));
    }

    let sub = args[0].as_str();
    let rest = &args[1..];
    let config_path = take_flag_value(rest, "--config").map(PathBuf::from);
    let as_json = rest.iter().any(|a| a == "--json");

    match sub {
        "init-config" => {
            let dir = take_flag_value(rest, "--dir").map(PathBuf::from);
            let created = init_local_config(dir.as_deref())?;
            Ok(format!(
                "Initialized local config at {}\n",
                created.display()
            ))
        }
        "status" => {
            let cfg = load_config(config_path.as_deref())?;
            format_status_output(&cfg, as_json)
        }
        "index" => {
            let cfg = load_config(config_path.as_deref())?;
            let only_source = take_flag_value(rest, "--source");
            let stats = build_index(&cfg, only_source.as_deref())?;
            if as_json {
                let payload = serde_json::json!({
                    "built_at_epoch": stats.built_at_epoch,
                    "total_entries": stats.total_entries,
                    "llms_lines": stats.llms_lines,
                    "by_kind": stats.by_kind,
                    "by_compat": stats.by_compat,
                });
                serde_json::to_string_pretty(&payload)
                    .map_err(|e| format!("JSON serialize failed: {e}"))
            } else {
                Ok(format!(
                    "Indexed {} entries across {} source(s) into {} (llms.txt: {} lines)\n",
                    stats.total_entries,
                    stats.sources.len(),
                    cfg.index_dir.display(),
                    stats.llms_lines
                ))
            }
        }
        "find" => {
            let cfg = load_config(config_path.as_deref())?;
            let entries = load_index_entries(&cfg.index_dir)?;
            let opts = parse_find_args(rest)?;
            let results = search_entries(&entries, &opts);
            format_find_output(&results, entries.len(), opts.json)
        }
        "show" => {
            let cfg = load_config(config_path.as_deref())?;
            let entries = load_index_entries(&cfg.index_dir)?;
            let id = first_positional(rest)
                .ok_or_else(|| "usage: ecc-ref show <id> [--json]".to_string())?;
            let entry = find_by_id(&entries, &id)?;
            format_show_output(entry, as_json)
        }
        "sync" => {
            let cfg = load_config(config_path.as_deref())?;
            let only_source = take_flag_value(rest, "--source");
            let dry_run = rest.iter().any(|a| a == "--dry-run");
            let report = sync_sources(&cfg, only_source.as_deref(), dry_run)?;
            format_sync_output(&report, as_json)
        }
        other => Err(format!(
            "unknown subcommand '{other}'. Run `ecc-ref --help`."
        )),
    }
}

fn take_flag_value(args: &[String], flag: &str) -> Option<String> {
    let prefix = format!("{flag}=");
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag && i + 1 < args.len() {
            return Some(args[i + 1].clone());
        }
        if let Some(v) = args[i].strip_prefix(&prefix) {
            return Some(v.to_string());
        }
        i += 1;
    }
    None
}

fn first_positional(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if matches!(
            a,
            "--config" | "--source" | "--kind" | "--compat" | "--limit" | "--dir"
        ) {
            i += 2;
            continue;
        }
        if a.starts_with("--") {
            i += 1;
            continue;
        }
        return Some(a.to_string());
    }
    None
}

fn parse_find_args(args: &[String]) -> Result<FindOptions, String> {
    let mut opts = FindOptions {
        limit: 5,
        ..FindOptions::default()
    };
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--kind" => {
                i += 1;
                opts.kind = Some(
                    args.get(i)
                        .ok_or_else(|| "--kind requires a value".to_string())?
                        .clone(),
                );
            }
            "--compat" => {
                i += 1;
                opts.compat = Some(
                    args.get(i)
                        .ok_or_else(|| "--compat requires a value".to_string())?
                        .clone(),
                );
            }
            "--source" => {
                i += 1;
                opts.source = Some(
                    args.get(i)
                        .ok_or_else(|| "--source requires a value".to_string())?
                        .clone(),
                );
            }
            "--config" => {
                i += 1;
                if args.get(i).is_none() {
                    return Err("--config requires a value".to_string());
                }
            }
            "--limit" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| "--limit requires an integer".to_string())?;
                opts.limit = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --limit '{raw}'"))?;
            }
            "--unmapped" => opts.unmapped_only = true,
            "--json" => opts.json = true,
            _ if a.starts_with("--kind=") => {
                opts.kind = Some(a.trim_start_matches("--kind=").to_string());
            }
            _ if a.starts_with("--compat=") => {
                opts.compat = Some(a.trim_start_matches("--compat=").to_string());
            }
            _ if a.starts_with("--source=") => {
                opts.source = Some(a.trim_start_matches("--source=").to_string());
            }
            _ if a.starts_with("--config=") => {}
            _ if a.starts_with("--limit=") => {
                let raw = a.trim_start_matches("--limit=");
                opts.limit = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --limit '{raw}'"))?;
            }
            _ if a.starts_with('-') => {
                return Err(format!("unknown flag '{a}'"));
            }
            _ => opts.query.push(a.to_string()),
        }
        i += 1;
    }
    Ok(opts)
}
