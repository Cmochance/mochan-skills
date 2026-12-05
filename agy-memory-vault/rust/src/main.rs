//! CLI entrypoint for `agy-memory-vault` (`ecc.memory.v1`).
//!
//! Reference: affaan-m/ECC@4adeee6 (scripts/memory.js, MIT)

use std::env;
use std::io::{self, Read};
use std::path::Path;
use std::process::ExitCode;

use serde_json::{Value, json};

use agy_memory_vault::format::{MAX_BODY_BYTES, sanitize_terminal_text};
use agy_memory_vault::mcp::{MemoryMcpService, ServiceSecurity, run_stdio_loop};
use agy_memory_vault::vault::{
    SaveInput, SearchOptions, VaultError, doctor_memory_vault, initialize_vault, read_memory_by_id,
    read_regular_text_file, resolve_vault_roots, save_memory, search_memories,
};

fn usage() -> &'static str {
    "agy-memory-vault (ecc.memory.v1 compatible)\n\
\n\
Usage:\n\
  agy-memory-vault init [--scope project|team|user] [--json]\n\
  agy-memory-vault save --title <text> (--stdin | --body-file <path>) [options]\n\
  agy-memory-vault handoff --from <harness> --target <harness> --title <text> (--stdin | --body-file <path>) [options]\n\
  agy-memory-vault search [query] [--scope <scope>] [--target-harness <harness>] [--kind <kind>] [--limit <n>] [--json]\n\
  agy-memory-vault read <memory-id> [--scope <scope>] [--json]\n\
  agy-memory-vault doctor [--scope <scope>] [--json]\n\
  agy-memory-vault mcp\n\
\n\
Options:\n\
  --scope <scope>            project (default), team, or user\n\
  --source-harness <name>    Originating harness (default: ECC_MEMORY_HARNESS or agy)\n\
  --target <name>            Repeatable target harness; defaults to all\n\
  --kind <kind>              context, decision, fact, handoff, lesson, note, preference, runbook\n\
  --tag <tag>                Repeatable lowercase tag\n\
  --link <memory-id>         Repeatable related memory ID\n\
  --stdin                    Read memory body from stdin\n\
  --body-file <path>         Read memory body from a regular, non-symlink file\n\
  --json                     Output structured JSON\n"
}

#[derive(Default)]
struct CliOpts {
    title: Option<String>,
    body_file: Option<String>,
    from: Option<String>,
    source_harness: Option<String>,
    target_harness: Option<String>,
    limit: Option<usize>,
    kinds: Vec<String>,
    links: Vec<String>,
    scopes: Vec<String>,
    tags: Vec<String>,
    targets: Vec<String>,
    json: bool,
    stdin: bool,
    help: bool,
    positionals: Vec<String>,
}

fn parse_args(args: &[String]) -> Result<(String, CliOpts), VaultError> {
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" {
        return Ok(("help".to_string(), CliOpts::default()));
    }
    let command = args[0].clone();
    let mut opts = CliOpts::default();
    let mut i = 1usize;
    while i < args.len() {
        let arg = args[i].as_str();
        let next_val = |idx: &mut usize, flag: &str| -> Result<String, VaultError> {
            *idx += 1;
            let v = args
                .get(*idx)
                .ok_or_else(|| VaultError::plain(format!("{flag} requires a value.")))?;
            if v.starts_with("--") {
                return Err(VaultError::plain(format!("{flag} requires a value.")));
            }
            Ok(v.clone())
        };
        match arg {
            "--help" | "-h" => opts.help = true,
            "--json" => opts.json = true,
            "--stdin" => opts.stdin = true,
            "--title" => opts.title = Some(next_val(&mut i, "--title")?),
            "--body-file" => opts.body_file = Some(next_val(&mut i, "--body-file")?),
            "--from" => opts.from = Some(next_val(&mut i, "--from")?),
            "--source-harness" => opts.source_harness = Some(next_val(&mut i, "--source-harness")?),
            "--target-harness" => opts.target_harness = Some(next_val(&mut i, "--target-harness")?),
            "--limit" => {
                let raw = next_val(&mut i, "--limit")?;
                let n: usize = raw
                    .parse()
                    .map_err(|_| VaultError::plain("--limit must be a positive integer."))?;
                opts.limit = Some(n);
            }
            "--kind" => opts.kinds.push(next_val(&mut i, "--kind")?),
            "--link" => opts.links.push(next_val(&mut i, "--link")?),
            "--scope" => opts.scopes.push(next_val(&mut i, "--scope")?),
            "--tag" => opts.tags.push(next_val(&mut i, "--tag")?),
            "--target" => opts.targets.push(next_val(&mut i, "--target")?),
            other if other.starts_with('-') => {
                return Err(VaultError::plain(format!("Unknown option: {other}")));
            }
            pos => opts.positionals.push(pos.to_string()),
        }
        i += 1;
    }
    Ok((command, opts))
}

fn read_body(opts: &CliOpts) -> Result<String, VaultError> {
    if opts.stdin == opts.body_file.is_some() {
        return Err(VaultError::plain(
            "Choose exactly one memory body source: --stdin or --body-file.",
        ));
    }
    if opts.stdin {
        let mut buf = Vec::new();
        let mut handle = io::stdin().take((MAX_BODY_BYTES + 1) as u64);
        handle
            .read_to_end(&mut buf)
            .map_err(|e| VaultError::plain(format!("Failed reading stdin: {e}")))?;
        if buf.len() > MAX_BODY_BYTES {
            return Err(VaultError::plain(format!(
                "memory body is too large (maximum {MAX_BODY_BYTES} bytes)."
            )));
        }
        String::from_utf8(buf).map_err(|_| {
            VaultError::plain("memory body from standard input must contain valid UTF-8 text.")
        })
    } else {
        let path = Path::new(opts.body_file.as_deref().unwrap());
        read_regular_text_file(path, "--body-file", MAX_BODY_BYTES, None)
    }
}

fn one_val(values: &[String], flag: &str, default: &str) -> Result<String, VaultError> {
    match values.len() {
        0 => Ok(default.to_string()),
        1 => Ok(values[0].clone()),
        _ => Err(VaultError::plain(format!(
            "{flag} may be provided only once."
        ))),
    }
}

fn write_json(val: &Value) {
    println!("{}", serde_json::to_string_pretty(val).unwrap());
}

fn run() -> Result<(), VaultError> {
    let args: Vec<String> = env::args().skip(1).collect();
    let (cmd, opts) = parse_args(&args)?;
    if opts.help || cmd == "help" {
        print!("{}", usage());
        return Ok(());
    }

    if matches!(cmd.as_str(), "init" | "save" | "handoff")
        && env::var("ECC_DRY_RUN").ok().as_deref() == Some("1")
    {
        return Err(VaultError::plain(format!(
            "memory {cmd} is disabled in dry-run mode; no files were written."
        )));
    }

    let roots = resolve_vault_roots(None, None, None, None)?;

    match cmd.as_str() {
        "mcp" => {
            let security = ServiceSecurity::from_env().map_err(VaultError::plain)?;
            let mut service = MemoryMcpService::new(roots, security);
            let stdin = io::stdin();
            let stdout = io::stdout();
            run_stdio_loop(&mut service, stdin.lock(), stdout.lock())
                .map_err(|e| VaultError::plain(format!("MCP stdio error: {e}")))?;
        }
        "init" => {
            if !opts.positionals.is_empty() {
                return Err(VaultError::plain(
                    "init does not accept positional arguments.",
                ));
            }
            let scopes_arg = if opts.scopes.is_empty() {
                None
            } else {
                Some(opts.scopes.as_slice())
            };
            let (scopes, dirs) = initialize_vault(&roots, scopes_arg)?;
            if opts.json {
                write_json(&json!({
                    "schemaVersion": "ecc.memory.init.v1",
                    "scopes": scopes,
                    "roots": {
                        "project": roots.project,
                        "team": roots.team,
                        "user": roots.user,
                    },
                    "directories": dirs,
                }));
            } else {
                println!(
                    "Initialized ECC memory scopes: {}",
                    sanitize_terminal_text(&scopes.join(", "))
                );
                for s in &scopes {
                    let p = roots.root_for(s)?;
                    println!(
                        "- {}: {}",
                        sanitize_terminal_text(s),
                        sanitize_terminal_text(&p.display().to_string())
                    );
                }
            }
        }
        "save" | "handoff" => {
            if !opts.positionals.is_empty() {
                return Err(VaultError::plain(format!(
                    "{cmd} does not accept positional arguments."
                )));
            }
            let title = opts
                .title
                .clone()
                .ok_or_else(|| VaultError::plain("--title is required."))?;
            if cmd == "handoff" && opts.from.is_none() {
                return Err(VaultError::plain("--from is required for handoffs."));
            }
            if cmd == "handoff" && opts.targets.is_empty() {
                return Err(VaultError::plain(
                    "At least one --target is required for handoffs.",
                ));
            }
            let body = read_body(&opts)?;
            let kind = if cmd == "handoff" {
                "handoff".to_string()
            } else {
                one_val(&opts.kinds, "--kind", "note")?
            };
            let scope = one_val(&opts.scopes, "--scope", "project")?;
            let source_harness = opts
                .from
                .clone()
                .or(opts.source_harness.clone())
                .or_else(|| {
                    env::var("ECC_MEMORY_HARNESS")
                        .ok()
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_else(|| "agy".to_string());
            let saved = save_memory(
                &roots,
                SaveInput {
                    id: None,
                    title,
                    body,
                    kind,
                    scope,
                    source_harness,
                    target_harnesses: opts.targets,
                    tags: opts.tags,
                    links: opts.links,
                },
            )?;
            if opts.json {
                write_json(&json!({
                    "schemaVersion": "ecc.memory.write.v1",
                    "memory": saved.memory.to_summary_json(),
                    "path": saved.vault_rel_path,
                }));
            } else {
                println!(
                    "Saved unreviewed {}: {}",
                    sanitize_terminal_text(&saved.memory.kind),
                    sanitize_terminal_text(&saved.memory.title)
                );
                println!("ID: {}", sanitize_terminal_text(&saved.memory.id));
                println!("Path: {}", sanitize_terminal_text(&saved.vault_rel_path));
            }
        }
        "search" => {
            let query = opts.positionals.join(" ");
            let res = search_memories(
                &roots,
                &query,
                SearchOptions {
                    scopes: if opts.scopes.is_empty() {
                        None
                    } else {
                        Some(opts.scopes)
                    },
                    kinds: if opts.kinds.is_empty() {
                        None
                    } else {
                        Some(opts.kinds)
                    },
                    trust: None,
                    target_harness: opts.target_harness,
                    limit: opts.limit.unwrap_or(20),
                },
            )?;
            if opts.json {
                write_json(&json!({
                    "schemaVersion": "ecc.memory.search.v1",
                    "query": query,
                    "results": res.results.iter().map(|h| json!({
                        "memory": h.memory.to_summary_json(),
                        "score": h.score,
                        "excerpt": h.excerpt,
                    })).collect::<Vec<_>>(),
                    "diagnostics": {
                        "invalidFiles": res.diagnostics.invalid_files.iter().map(|d| d.to_json()).collect::<Vec<_>>(),
                        "invalidFileCount": res.diagnostics.invalid_file_count,
                        "skippedSymlinks": res.diagnostics.skipped_symlinks,
                        "skippedSymlinkCount": res.diagnostics.skipped_symlink_count,
                        "scannedBytes": res.diagnostics.scanned_bytes,
                        "truncated": res.diagnostics.truncated,
                        "diagnosticsTruncated": res.diagnostics.diagnostics_truncated,
                    }
                }));
            } else if res.results.is_empty() {
                println!("No matching memories found.");
            } else {
                for item in &res.results {
                    println!(
                        "[{}] {} — {} (score {})",
                        sanitize_terminal_text(&item.memory.trust),
                        sanitize_terminal_text(&item.memory.id),
                        sanitize_terminal_text(&item.memory.title),
                        item.score
                    );
                    println!("  {}", sanitize_terminal_text(&item.excerpt));
                }
            }
        }
        "read" => {
            if opts.positionals.len() != 1 {
                return Err(VaultError::plain("read requires exactly one memory ID."));
            }
            let scopes_arg = if opts.scopes.is_empty() {
                None
            } else {
                Some(opts.scopes.as_slice())
            };
            let res = read_memory_by_id(&roots, &opts.positionals[0], scopes_arg, None)?;
            if opts.json {
                write_json(&json!({
                    "schemaVersion": "ecc.memory.read.v1",
                    "memory": res.memory.to_full_json(),
                    "path": res.path,
                    "backlinks": res.backlinks.iter().map(|m| m.to_summary_json()).collect::<Vec<_>>(),
                    "backlinksTruncated": res.backlinks_truncated,
                }));
            } else {
                println!(
                    "[{}] {}",
                    sanitize_terminal_text(&res.memory.trust),
                    sanitize_terminal_text(&res.memory.title)
                );
                println!("ID: {}", sanitize_terminal_text(&res.memory.id));
                println!(
                    "Source: {}",
                    sanitize_terminal_text(&res.memory.source_harness)
                );
                println!(
                    "Targets: {}",
                    sanitize_terminal_text(&res.memory.target_harnesses.join(", "))
                );
                println!("\n{}\n", sanitize_terminal_text(&res.memory.body));
                let bl: Vec<&str> = res.backlinks.iter().map(|m| m.id.as_str()).collect();
                println!(
                    "Backlinks: {}",
                    if bl.is_empty() {
                        "none".to_string()
                    } else {
                        sanitize_terminal_text(&bl.join(", "))
                    }
                );
            }
        }
        "doctor" => {
            if !opts.positionals.is_empty() {
                return Err(VaultError::plain(
                    "doctor does not accept positional arguments.",
                ));
            }
            let scopes_arg = if opts.scopes.is_empty() {
                None
            } else {
                Some(opts.scopes.as_slice())
            };
            let report = doctor_memory_vault(&roots, scopes_arg, None)?;
            if opts.json {
                write_json(&report.to_json());
            } else {
                println!(
                    "ECC memory doctor: {}",
                    if report.ok { "PASS" } else { "ISSUES FOUND" }
                );
                println!("Memories: {}", report.memory_count);
                println!("Invalid files: {}", report.invalid_file_count);
                println!("Duplicate IDs: {}", report.duplicate_id_count);
                println!("Broken links: {}", report.broken_link_count);
                println!("Skipped symlinks: {}", report.skipped_symlink_count);
            }
        }
        other => {
            return Err(VaultError::plain(format!(
                "Unknown memory command: {other}"
            )));
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {}", sanitize_terminal_text(&e.message));
            ExitCode::FAILURE
        }
    }
}
