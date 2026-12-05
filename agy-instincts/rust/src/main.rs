//! CLI entrypoint for `agy-instincts` (Continuous Learning v2 for Antigravity CLI).

use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use serde_json::{Value, json};

use agy_instincts::extractor::{
    DEFAULT_MODEL, build_extraction_prompt, parse_extractor_output, run_agy_extractor,
};
use agy_instincts::store::{
    Instinct, InstinctStore, detect_project, now_iso8601_utc, resolve_data_dir, slugify_id,
    validate_instinct_id,
};
use agy_instincts::transcript::{
    DEFAULT_MAX_PAYLOAD_BYTES, default_agy_data_dir, scan_transcripts,
};

fn usage() -> &'static str {
    "agy-instincts — Zero-hook Continuous Learning for Antigravity CLI\n\
\n\
Usage:\n\
  agy-instincts scan [--analyze] [--dry-run] [--from-json <path>] [--model <id>] [--agy-data-dir <dir>] [--json]\n\
  agy-instincts status [--json]\n\
  agy-instincts list [--scope project|global|all] [--json]\n\
  agy-instincts add --trigger <text> --action <text> [--id <slug>] [--domain <name>] [--scope project|global] [--confidence <0.3-0.9>] [--evidence <text>]\n\
  agy-instincts promote <id> [--force] [--to-memory-vault] [--vault-bin <path>]\n\
  agy-instincts export [--scope project|global|all] [--output <path>]\n\
  agy-instincts import <path> [--scope project|global]\n\
  agy-instincts projects [--json]\n"
}

fn confidence_bar(c: f64) -> String {
    let filled = ((c * 10.0).round() as usize).clamp(0, 10);
    format!("{}{}", "█".repeat(filled), "░".repeat(10 - filled))
}

fn export_to_memory_vault(inst: &Instinct, vault_bin: &str) -> Result<String, String> {
    let kind = if inst.domain == "code-style" || inst.domain == "tooling" {
        "preference"
    } else {
        "lesson"
    };
    let body = format!(
        "Trigger: {}\n\nAction: {}\n\nConfidence: {:.2} ({} observations)\n\nEvidence:\n{}",
        inst.trigger,
        inst.action,
        inst.confidence,
        inst.observations,
        inst.evidence
            .iter()
            .map(|e| format!("- {e}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let mut child = Command::new(vault_bin)
        .args([
            "save",
            "--title",
            &format!("Instinct: {}", inst.id),
            "--kind",
            kind,
            "--scope",
            "project",
            "--tag",
            "instinct",
            "--tag",
            &inst.domain,
            "--stdin",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed launching `{vault_bin}`: {e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(body.as_bytes())
            .map_err(|e| format!("Failed piping body to memory vault: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("Failed waiting for `{vault_bin}`: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "`{vault_bin} save` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print!("{}", usage());
        return Ok(());
    }
    let cmd = args[0].as_str();
    let rest = &args[1..];
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let store = InstinctStore::new(resolve_data_dir(None));
    let ctx = detect_project(&cwd);

    match cmd {
        "scan" => {
            let mut analyze = false;
            let mut dry_run = false;
            let mut json_out = false;
            let mut model = DEFAULT_MODEL.to_string();
            let mut from_json: Option<PathBuf> = None;
            let mut agy_data_dir = default_agy_data_dir();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--analyze" => analyze = true,
                    "--dry-run" => dry_run = true,
                    "--json" => json_out = true,
                    "--model" => {
                        i += 1;
                        model = rest.get(i).ok_or("--model requires a value")?.clone();
                    }
                    "--from-json" => {
                        i += 1;
                        from_json = Some(PathBuf::from(
                            rest.get(i).ok_or("--from-json requires a path")?,
                        ));
                    }
                    "--agy-data-dir" => {
                        i += 1;
                        agy_data_dir =
                            PathBuf::from(rest.get(i).ok_or("--agy-data-dir requires a path")?);
                    }
                    other => return Err(format!("Unknown scan option: {other}")),
                }
                i += 1;
            }

            let prev_wm = store.load_watermarks();
            let report = scan_transcripts(&agy_data_dir, &prev_wm, DEFAULT_MAX_PAYLOAD_BYTES);

            let mut applied: Vec<Value> = Vec::new();
            let prompt_bytes = if !report.signals.is_empty() {
                build_extraction_prompt(&ctx, &report.signals).len()
            } else {
                0
            };

            if let Some(ref json_path) = from_json {
                let raw = fs::read_to_string(json_path)
                    .map_err(|e| format!("Cannot read {}: {e}", json_path.display()))?;
                let candidates = parse_extractor_output(&raw, &ctx)?;
                store.register_project(&ctx)?;
                for cand in candidates {
                    let (saved, created) = store.upsert(cand.instinct, cand.contradict)?;
                    applied.push(json!({
                        "id": saved.id,
                        "scope": saved.scope,
                        "confidence": saved.confidence,
                        "action": if created { "created" } else { "updated" },
                    }));
                }
                if !dry_run {
                    store.save_watermarks(&report.updated_watermarks)?;
                }
            } else if analyze && !report.signals.is_empty() && !dry_run {
                let prompt = build_extraction_prompt(&ctx, &report.signals);
                let raw = run_agy_extractor(&model, &prompt)?;
                let candidates = parse_extractor_output(&raw, &ctx)?;
                store.register_project(&ctx)?;
                for cand in candidates {
                    let (saved, created) = store.upsert(cand.instinct, cand.contradict)?;
                    applied.push(json!({
                        "id": saved.id,
                        "scope": saved.scope,
                        "confidence": saved.confidence,
                        "action": if created { "created" } else { "updated" },
                    }));
                }
                store.save_watermarks(&report.updated_watermarks)?;
            } else if !dry_run && !analyze {
                // In 0-token scan-only mode, persist watermarks only when caller isn't deferring analysis;
                // keep watermarks untouched on --dry-run so signals remain available for --analyze.
                store.save_watermarks(&report.updated_watermarks)?;
            }

            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "project": { "id": ctx.id, "name": ctx.name },
                        "files_scanned": report.files_scanned,
                        "bytes_read": report.bytes_read,
                        "signal_count": report.signals.len(),
                        "prompt_bytes": prompt_bytes,
                        "model": model,
                        "dry_run": dry_run,
                        "signals": report.signals.iter().map(|s| s.to_json()).collect::<Vec<_>>(),
                        "applied": applied,
                    }))
                    .unwrap()
                );
            } else {
                println!(
                    "Scanned {} transcript(s) ({} bytes) -> {} signal(s) (prompt ~{} bytes, model={})",
                    report.files_scanned,
                    report.bytes_read,
                    report.signals.len(),
                    prompt_bytes,
                    model
                );
                for s in report.signals.iter().take(10) {
                    println!("  [{}] {}", s.kind, s.summary);
                }
                if !applied.is_empty() {
                    println!("Applied {} instinct update(s).", applied.len());
                }
            }
        }
        "status" => {
            let json_out = rest.iter().any(|a| a == "--json");
            let proj_insts = store.list_project(&ctx.id);
            let global_insts = store.list_global();
            let wm = store.load_watermarks();
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "data_dir": store.data_dir,
                        "project": { "id": ctx.id, "name": ctx.name, "count": proj_insts.len() },
                        "global_count": global_insts.len(),
                        "tracked_transcripts": wm.len(),
                        "project_instincts": proj_insts.iter().map(Instinct::to_json).collect::<Vec<_>>(),
                        "global_instincts": global_insts.iter().map(Instinct::to_json).collect::<Vec<_>>(),
                    }))
                    .unwrap()
                );
            } else {
                println!(
                    "agy-instincts | project={} ({}) | tracked transcripts={}",
                    ctx.name,
                    ctx.id,
                    wm.len()
                );
                println!("Project instincts ({}):", proj_insts.len());
                for inst in &proj_insts {
                    println!(
                        "  {} {:4.0}% [{}] {} -> {}",
                        confidence_bar(inst.confidence),
                        inst.confidence * 100.0,
                        inst.domain,
                        inst.id,
                        inst.trigger
                    );
                }
                println!("Global instincts ({}):", global_insts.len());
                for inst in &global_insts {
                    println!(
                        "  {} {:4.0}% [{}] {} -> {}",
                        confidence_bar(inst.confidence),
                        inst.confidence * 100.0,
                        inst.domain,
                        inst.id,
                        inst.trigger
                    );
                }
            }
        }
        "list" => {
            let mut scope = "all".to_string();
            let mut json_out = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--json" => json_out = true,
                    "--scope" => {
                        i += 1;
                        scope = rest.get(i).ok_or("--scope requires a value")?.clone();
                    }
                    other => return Err(format!("Unknown list option: {other}")),
                }
                i += 1;
            }
            let mut items = Vec::new();
            if scope == "project" || scope == "all" {
                items.extend(store.list_project(&ctx.id));
            }
            if scope == "global" || scope == "all" {
                items.extend(store.list_global());
            }
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &items.iter().map(Instinct::to_json).collect::<Vec<_>>()
                    )
                    .unwrap()
                );
            } else if items.is_empty() {
                println!("No instincts found (scope={scope}).");
            } else {
                for inst in &items {
                    println!(
                        "[{}] {} ({:.2}, {}) — {}: {}",
                        inst.scope,
                        inst.id,
                        inst.confidence,
                        inst.domain,
                        inst.trigger,
                        inst.action
                    );
                }
            }
        }
        "add" => {
            let mut id: Option<String> = None;
            let mut trigger: Option<String> = None;
            let mut action: Option<String> = None;
            let mut domain = "workflow".to_string();
            let mut scope = "project".to_string();
            let mut confidence = 0.70f64;
            let mut evidence: Vec<String> = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--id" => {
                        i += 1;
                        id = Some(rest.get(i).ok_or("--id requires a value")?.clone());
                    }
                    "--trigger" => {
                        i += 1;
                        trigger = Some(rest.get(i).ok_or("--trigger requires a value")?.clone());
                    }
                    "--action" => {
                        i += 1;
                        action = Some(rest.get(i).ok_or("--action requires a value")?.clone());
                    }
                    "--domain" => {
                        i += 1;
                        domain = rest.get(i).ok_or("--domain requires a value")?.clone();
                    }
                    "--scope" => {
                        i += 1;
                        scope = rest.get(i).ok_or("--scope requires a value")?.clone();
                    }
                    "--confidence" => {
                        i += 1;
                        confidence = rest
                            .get(i)
                            .ok_or("--confidence requires a value")?
                            .parse::<f64>()
                            .map_err(|_| "--confidence must be a float")?;
                    }
                    "--evidence" => {
                        i += 1;
                        evidence.push(rest.get(i).ok_or("--evidence requires a value")?.clone());
                    }
                    other => return Err(format!("Unknown add option: {other}")),
                }
                i += 1;
            }
            let trigger = trigger.ok_or("--trigger is required")?;
            let action = action.ok_or("--action is required")?;
            let final_id = match id {
                Some(raw) => {
                    validate_instinct_id(&raw)?;
                    raw
                }
                None => slugify_id(&trigger),
            };
            let eff_scope = if scope == "global" || ctx.id == "global" {
                "global".to_string()
            } else {
                "project".to_string()
            };
            store.register_project(&ctx)?;
            let now = now_iso8601_utc();
            let (saved, created) = store.upsert(
                Instinct {
                    id: final_id,
                    trigger,
                    action,
                    domain,
                    confidence,
                    scope: eff_scope.clone(),
                    source: "manual".to_string(),
                    project_id: if eff_scope == "project" {
                        Some(ctx.id.clone())
                    } else {
                        None
                    },
                    project_name: if eff_scope == "project" {
                        Some(ctx.name.clone())
                    } else {
                        None
                    },
                    observations: 1,
                    evidence,
                    created_at: now.clone(),
                    updated_at: now,
                },
                false,
            )?;
            println!(
                "{} instinct '{}' ({}, confidence {:.2})",
                if created { "Created" } else { "Updated" },
                saved.id,
                saved.scope,
                saved.confidence
            );
        }
        "promote" => {
            let mut target_id: Option<String> = None;
            let mut force = false;
            let mut to_vault = false;
            let mut vault_bin = "agy-memory-vault".to_string();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--force" => force = true,
                    "--to-memory-vault" => to_vault = true,
                    "--vault-bin" => {
                        i += 1;
                        vault_bin = rest.get(i).ok_or("--vault-bin requires a path")?.clone();
                    }
                    other if other.starts_with('-') => {
                        return Err(format!("Unknown promote option: {other}"));
                    }
                    pos => target_id = Some(pos.to_string()),
                }
                i += 1;
            }
            let id = target_id.ok_or("promote requires an instinct <id>")?;
            let promoted = store.promote(&id, force)?;
            println!(
                "Promoted '{}' to global scope (confidence {:.2}, {} observations).",
                promoted.id, promoted.confidence, promoted.observations
            );
            if to_vault {
                let out = export_to_memory_vault(&promoted, &vault_bin)?;
                println!("{out}");
            }
        }
        "export" => {
            let mut scope = "all".to_string();
            let mut output: Option<PathBuf> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--scope" => {
                        i += 1;
                        scope = rest.get(i).ok_or("--scope requires a value")?.clone();
                    }
                    "--output" => {
                        i += 1;
                        output = Some(PathBuf::from(
                            rest.get(i).ok_or("--output requires a path")?,
                        ));
                    }
                    other => return Err(format!("Unknown export option: {other}")),
                }
                i += 1;
            }
            let mut items = Vec::new();
            if scope == "project" || scope == "all" {
                items.extend(store.list_project(&ctx.id));
            }
            if scope == "global" || scope == "all" {
                items.extend(store.list_global());
            }
            let payload = serde_json::to_string_pretty(&json!({
                "schema": "agy.instincts.export.v1",
                "exported_at": now_iso8601_utc(),
                "instincts": items.iter().map(Instinct::to_json).collect::<Vec<_>>(),
            }))
            .unwrap();
            if let Some(out_path) = output {
                fs::write(&out_path, format!("{payload}\n"))
                    .map_err(|e| format!("Failed writing {}: {e}", out_path.display()))?;
                println!(
                    "Exported {} instinct(s) to {}",
                    items.len(),
                    out_path.display()
                );
            } else {
                println!("{payload}");
            }
        }
        "import" => {
            let mut path_arg: Option<PathBuf> = None;
            let mut override_scope: Option<String> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--scope" => {
                        i += 1;
                        override_scope =
                            Some(rest.get(i).ok_or("--scope requires a value")?.clone());
                    }
                    other if other.starts_with('-') => {
                        return Err(format!("Unknown import option: {other}"));
                    }
                    pos => path_arg = Some(PathBuf::from(pos)),
                }
                i += 1;
            }
            let path = path_arg.ok_or("import requires a JSON file path")?;
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| format!("Cannot inspect {}: {e}", path.display()))?;
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err("Import path must be a regular, non-symlink file.".to_string());
            }
            let raw = fs::read_to_string(&path)
                .map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
            let val: Value =
                serde_json::from_str(&raw).map_err(|e| format!("Invalid JSON: {e}"))?;
            let arr = val
                .get("instincts")
                .and_then(Value::as_array)
                .or_else(|| val.as_array())
                .ok_or("Import JSON must contain an 'instincts' array or top-level array.")?;
            store.register_project(&ctx)?;
            let mut count = 0usize;
            for item in arr {
                let mut inst = Instinct::from_json(item)?;
                if let Some(ref sc) = override_scope {
                    inst.scope = if sc == "global" {
                        "global".to_string()
                    } else {
                        "project".to_string()
                    };
                }
                if inst.scope == "project" && inst.project_id.is_none() {
                    if ctx.id == "global" {
                        inst.scope = "global".to_string();
                    } else {
                        inst.project_id = Some(ctx.id.clone());
                        inst.project_name = Some(ctx.name.clone());
                    }
                }
                inst.source = "imported".to_string();
                store.upsert(inst, false)?;
                count += 1;
            }
            println!(
                "Imported {count} instinct(s) from {}",
                Path::new(&path).display()
            );
        }
        "projects" => {
            let json_out = rest.iter().any(|a| a == "--json");
            let reg = store.load_projects_registry();
            let all = store.list_all_projects();
            if json_out {
                let rows: Vec<Value> = all
                    .iter()
                    .map(|(pid, list)| {
                        let name = reg
                            .get(pid)
                            .and_then(|v| v.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("unknown");
                        json!({ "id": pid, "name": name, "count": list.len() })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&rows).unwrap());
            } else if all.is_empty() {
                println!("No project-scoped instincts recorded yet.");
            } else {
                for (pid, list) in &all {
                    let name = reg
                        .get(pid)
                        .and_then(|v| v.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    println!("  {pid}  {name}  ({} instincts)", list.len());
                }
            }
        }
        other => return Err(format!("Unknown command: {other}")),
    }

    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}
