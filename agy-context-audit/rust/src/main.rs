//! CLI and `SessionStart` hook binary (`agy-audit`) for `agy-context-audit`.

use std::env;
use std::fs;
use std::io::{self, IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde::Serialize;

use agy_context_audit::config::{
    Config, DEFAULT_INTERVAL_DAYS, DEFAULT_TIMELINE_FILENAME, load_config, resolve_agy_config_dir,
    resolve_config_path,
};
use agy_context_audit::fs_safe::{
    FileLock, MAX_FILE_BYTES, atomic_write_no_follow, ensure_not_symlink, expand_tilde,
    lock_path_for, parent_dir_of,
};
use agy_context_audit::git::resolve_project;
use agy_context_audit::time_util::{format_date_utc, now_epoch_secs, parse_timestamp};
use agy_context_audit::timeline::HistoryEntry;
use agy_context_audit::{
    AuditScope, TIMELINE_FILE_MODE, compute_status, load_or_new_timeline, mark_audited,
    normalize_note, run_hook, sanitize_inline,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");

const USAGE: &str = "\
agy-audit — periodic dual-scope (project + global) context audit CLI & SessionStart hook

Usage:
  agy-audit [--config <path>] <command> [options]
  agy-audit                    # with piped (non-TTY) stdin, runs `hook` mode automatically

Commands:
  hook      Read SessionStart JSON on stdin; emit {} or [context-audit due] systemMessage
  status    Show read-only audit status for global and current/all projects
  mark      Atomically record a completed audit timestamp and prepend a History entry
  init      Create config (~/.gemini/config/agy-context-audit.json) and timeline Markdown
  doctor    Validate config, timeline integrity, permissions, symlinks, and hook binary

Global options:
  --config <path>   Override config file path (or set AGY_AUDIT_CONFIG; supports ~/)
  -h, --help        Show help
  -V, --version     Show version

Examples:
  agy-audit init --timeline ~/github/.context-audit-timeline.md --workspace-root ~/github
  agy-audit status --all --json
  agy-audit mark --scope project --note \"slim AGENTS.md to 22 lines\"
  agy-audit mark --scope all --note \"project + global hygiene complete\"
  agy-audit doctor --json
";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        if io::stdin().is_terminal() {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        return match handle_hook(&[], None) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => {
                println!("{{}}");
                ExitCode::SUCCESS
            }
        };
    }

    // Parse optional leading `--config <path>` before the subcommand.
    let mut leading_config: Option<String> = None;
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--config" => {
                match next_val_flag_safe(&args, &mut idx, "--config") {
                    Ok(v) => leading_config = Some(v.to_string()),
                    Err(e) => {
                        eprintln!("error: {e}");
                        return ExitCode::from(2);
                    }
                }
                idx += 1;
            }
            "-h" | "--help" | "help" => {
                print!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            "-V" | "--version" => {
                println!("agy-audit {VERSION}");
                return ExitCode::SUCCESS;
            }
            _ => break,
        }
    }

    if idx >= args.len() {
        eprintln!("error: missing command\n\n{USAGE}");
        return ExitCode::from(2);
    }

    let sub = args[idx].as_str();
    let rest = &args[idx + 1..];

    let res = match sub {
        "hook" => handle_hook(rest, leading_config),
        "status" => handle_status(rest, leading_config),
        "mark" => handle_mark(rest, leading_config),
        "init" => handle_init(rest, leading_config),
        "doctor" => handle_doctor(rest, leading_config),
        other => Err(format!("unknown command {other:?}\n\n{USAGE}")),
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            if sub == "hook" {
                // Fail-open strictly for SessionStart hooks so CLI startup never blocks.
                println!("{{}}");
                ExitCode::SUCCESS
            } else {
                eprintln!("error: {msg}");
                ExitCode::from(2)
            }
        }
    }
}

fn handle_hook(args: &[String], mut config_arg: Option<String>) -> Result<(), String> {
    let mut now_override: Option<i64> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!(
                    "Usage: agy-audit hook [--config <path>] [--now <rfc3339>]\n\
                     Reads SessionStart JSON payload from stdin and prints hook JSON to stdout."
                );
                return Ok(());
            }
            "--config" => {
                config_arg = Some(next_val_flag_safe(args, &mut i, "--config")?.to_string());
            }
            "--now" => {
                now_override = Some(parse_timestamp(next_val_flag_safe(args, &mut i, "--now")?)?);
            }
            other => return Err(format!("unknown flag for hook: {other}")),
        }
        i += 1;
    }

    let (cfg_path, explicit) = resolve_config_path(config_arg.as_deref())?;
    let (cfg, _) = load_config(&cfg_path, explicit)?;
    let now = match now_override {
        Some(ts) => ts,
        None => now_epoch_secs()?,
    };

    let mut stdin_buf = String::new();
    io::stdin()
        .take(65_536)
        .read_to_string(&mut stdin_buf)
        .map_err(|e| format!("failed reading stdin: {e}"))?;

    println!("{}", run_hook(&stdin_buf, &cfg, now));
    Ok(())
}

fn handle_status(args: &[String], mut config_arg: Option<String>) -> Result<(), String> {
    let mut cwd_arg: Option<PathBuf> = None;
    let mut include_all = false;
    let mut as_json = false;
    let mut now_override: Option<i64> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!(
                    "Usage: agy-audit status [--cwd <dir>] [--all] [--json] [--config <path>] [--now <rfc3339>]"
                );
                return Ok(());
            }
            "--config" => {
                config_arg = Some(next_val_flag_safe(args, &mut i, "--config")?.to_string());
            }
            "--cwd" => cwd_arg = Some(expand_tilde(next_val_flag_safe(args, &mut i, "--cwd")?)),
            "--all" => include_all = true,
            "--json" => as_json = true,
            "--now" => {
                now_override = Some(parse_timestamp(next_val_flag_safe(args, &mut i, "--now")?)?);
            }
            other => return Err(format!("unknown flag for status: {other}")),
        }
        i += 1;
    }

    let (cfg_path, explicit) = resolve_config_path(config_arg.as_deref())?;
    let (cfg, _) = load_config(&cfg_path, explicit)?;
    let cwd = resolve_cwd(cwd_arg)?;
    let now = match now_override {
        Some(ts) => ts,
        None => now_epoch_secs()?,
    };

    let report = compute_status(&cwd, &cfg, now, include_all)?;
    if as_json {
        let out = serde_json::to_string_pretty(&report)
            .map_err(|e| format!("failed serializing JSON: {e}"))?;
        println!("{out}");
        return Ok(());
    }

    println!(
        "timeline: {} (exists={}, interval={}d)",
        sanitize_inline(&report.timeline_path),
        report.timeline_exists,
        report.interval_days
    );
    println!(
        "global:   {} (due={}, last={})",
        format_age(report.global.age_days),
        report.global.due,
        report.global.last_audited.as_deref().unwrap_or("never")
    );
    if let Some(proj) = &report.current_project {
        println!(
            "project:  {} | {} (due={}, tracked={}, registered={}, last={})",
            sanitize_inline(&proj.id),
            format_age(proj.age_days),
            proj.due,
            report.current_project_tracked.unwrap_or(false),
            proj.registered,
            proj.last_audited.as_deref().unwrap_or("never")
        );
    } else {
        println!("project:  (not inside a Git repository)");
    }
    println!(
        "prompt:   {}",
        if report.hook_would_prompt {
            "YES"
        } else {
            "NO"
        }
    );

    if !report.projects.is_empty() {
        println!("\nProjects ({}):", report.projects.len());
        for p in &report.projects {
            let state = if p.due { "DUE " } else { "OK  " };
            println!(
                "  [{state}] {:<28} last={:<20} ({})",
                sanitize_inline(&p.id),
                p.last_audited.as_deref().unwrap_or("never"),
                format_age(p.age_days)
            );
        }
    }
    Ok(())
}

fn handle_mark(args: &[String], mut config_arg: Option<String>) -> Result<(), String> {
    let mut cwd_arg: Option<PathBuf> = None;
    let mut scope_arg: Option<AuditScope> = None;
    let mut project_arg: Option<String> = None;
    let mut note_arg = String::new();
    let mut at_arg: Option<i64> = None;
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!(
                    "Usage: agy-audit mark --scope <project|global|all> [--project <id>] [--cwd <dir>] [--note <text>] [--at <rfc3339>] [--json] [--config <path>]"
                );
                return Ok(());
            }
            "--config" => {
                config_arg = Some(next_val_flag_safe(args, &mut i, "--config")?.to_string());
            }
            "--cwd" => cwd_arg = Some(expand_tilde(next_val_flag_safe(args, &mut i, "--cwd")?)),
            "--scope" => {
                scope_arg = Some(AuditScope::parse(next_val_flag_safe(
                    args, &mut i, "--scope",
                )?)?);
            }
            "--project" => {
                project_arg = Some(next_val_flag_safe(args, &mut i, "--project")?.to_string());
            }
            "--note" => note_arg = next_val_raw(args, &mut i, "--note")?.to_string(),
            "--at" => at_arg = Some(parse_timestamp(next_val_flag_safe(args, &mut i, "--at")?)?),
            "--json" => as_json = true,
            other => return Err(format!("unknown flag for mark: {other}")),
        }
        i += 1;
    }

    let scope =
        scope_arg.ok_or_else(|| "missing required --scope <project|global|all>".to_string())?;
    let (cfg_path, explicit) = resolve_config_path(config_arg.as_deref())?;
    let (cfg, _) = load_config(&cfg_path, explicit)?;
    let cwd = resolve_cwd(cwd_arg)?;
    let at_epoch = match at_arg {
        Some(ts) => ts,
        None => now_epoch_secs()?,
    };

    let result = mark_audited(
        &cwd,
        &cfg,
        scope,
        project_arg.as_deref(),
        &note_arg,
        at_epoch,
    )?;

    if as_json {
        let out = serde_json::to_string_pretty(&result)
            .map_err(|e| format!("failed serializing JSON: {e}"))?;
        println!("{out}");
    } else {
        let target = sanitize_inline(result.project.as_deref().unwrap_or("global"));
        println!(
            "marked scope={} target={} at={} ({})",
            result.scope.as_str(),
            target,
            result.timestamp,
            sanitize_inline(&result.timeline_path)
        );
    }
    Ok(())
}

fn handle_init(args: &[String], mut config_arg: Option<String>) -> Result<(), String> {
    let mut timeline_arg: Option<String> = None;
    let mut roots: Vec<String> = Vec::new();
    let mut interval_days = DEFAULT_INTERVAL_DAYS;
    let mut force = false;
    let mut seed_today = false;
    let mut seed_note = "initial seed".to_string();
    let mut cwd_arg: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!(
                    "Usage: agy-audit init [--timeline <path>] [--workspace-root <dir>]... [--interval-days <n>] [--seed-today] [--note <text>] [--cwd <dir>] [--force] [--config <path>]"
                );
                return Ok(());
            }
            "--config" => {
                config_arg = Some(next_val_flag_safe(args, &mut i, "--config")?.to_string());
            }
            "--timeline" => {
                timeline_arg = Some(next_val_flag_safe(args, &mut i, "--timeline")?.to_string());
            }
            "--workspace-root" => {
                roots.push(next_val_flag_safe(args, &mut i, "--workspace-root")?.to_string());
            }
            "--interval-days" => {
                interval_days = next_val_flag_safe(args, &mut i, "--interval-days")?
                    .parse::<u64>()
                    .map_err(|_| "--interval-days must be a positive integer".to_string())?;
            }
            "--seed-today" => seed_today = true,
            "--note" => seed_note = next_val_raw(args, &mut i, "--note")?.to_string(),
            "--cwd" => cwd_arg = Some(expand_tilde(next_val_flag_safe(args, &mut i, "--cwd")?)),
            "--force" => force = true,
            other => return Err(format!("unknown flag for init: {other}")),
        }
        i += 1;
    }

    let (cfg_path, _) = resolve_config_path(config_arg.as_deref())?;
    let cwd = resolve_cwd(cwd_arg)?;

    let mut normalized_roots = Vec::with_capacity(roots.len());
    for raw in roots {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("--workspace-root must not be empty".to_string());
        }
        normalized_roots.push(normalize_config_path(trimmed, &cwd, true));
    }

    let mut cfg = Config {
        interval_days,
        workspace_roots: normalized_roots,
        ..Config::default()
    };

    if let Some(raw_tl) = timeline_arg {
        let trimmed = raw_tl.trim();
        if trimmed.is_empty() {
            return Err("--timeline must not be empty".to_string());
        }
        cfg.timeline_path = normalize_config_path(trimmed, &cwd, false);
    } else if let Some(first_root) = cfg.workspace_roots.first() {
        let p = Path::new(first_root).join(DEFAULT_TIMELINE_FILENAME);
        cfg.timeline_path = p.to_string_lossy().into_owned();
    }
    cfg.validate()?;

    let cfg_exists = fs::symlink_metadata(&cfg_path).is_ok();
    let effective_cfg = if cfg_exists && !force {
        let (loaded, _) = load_config(&cfg_path, true)?;
        loaded
    } else {
        cfg.clone()
    };

    // Validate timeline path resolution AND any existing timeline file BEFORE writing config so a
    // failed `init --force` never replaces a working config.
    let resolved = resolve_project(&cwd, &effective_cfg);
    let timeline_path = effective_cfg.resolve_timeline_path(
        resolved.as_ref().map(|p| p.main_root.as_path()),
        resolved.as_ref().and_then(|p| p.matched_root.as_deref()),
    )?;
    let now = now_epoch_secs()?;
    if fs::symlink_metadata(&timeline_path).is_ok() {
        let _ = load_or_new_timeline(&timeline_path, now, effective_cfg.interval_days)?;
    }

    if cfg_exists && !force {
        println!(
            "config already exists (kept; pass --force to overwrite): {}",
            cfg_path.display()
        );
    } else {
        if let Some(parent) = parent_dir_of(&cfg_path) {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed creating config dir {}: {e}", parent.display()))?;
        }
        let json = serde_json::to_string_pretty(&effective_cfg)
            .map_err(|e| format!("failed serializing config: {e}"))?;
        atomic_write_no_follow(&cfg_path, &format!("{json}\n"), 0o600)?;
        println!("wrote config (0600): {}", cfg_path.display());
    }

    if let Some(parent) = parent_dir_of(&timeline_path) {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed creating timeline dir {}: {e}", parent.display()))?;
    }

    let _lock = FileLock::acquire_for(&timeline_path, std::time::Duration::from_millis(1_000))?;
    let (mut tl, existed) = load_or_new_timeline(&timeline_path, now, effective_cfg.interval_days)?;
    if seed_today {
        if existed && !force {
            println!(
                "timeline already exists (kept; use `agy-audit mark --scope all` to update timestamps without touching config): {}",
                timeline_path.display()
            );
            return Ok(());
        }
        let clean_note = normalize_note(&seed_note, "initial seed");
        tl.interval_days = effective_cfg.interval_days;
        tl.updated_at = now;
        tl.global.last_audited = Some(now);
        tl.global.note = clean_note.clone();
        let seeded_desc = if let Some(p) = resolved.as_ref().filter(|p| p.tracked) {
            let main_str = p.main_root.to_string_lossy().into_owned();
            tl.ensure_project(&p.id, &main_str, now);
            if let Some(entry) = tl.projects.get_mut(&p.id) {
                entry.last_audited = Some(now);
                entry.note = clean_note.clone();
            }
            tl.push_history(
                HistoryEntry {
                    timestamp: now,
                    scope: "all".to_string(),
                    target: p.id.clone(),
                    note: clean_note,
                },
                effective_cfg.max_history,
            );
            format!("global + project={}", p.id)
        } else {
            tl.push_history(
                HistoryEntry {
                    timestamp: now,
                    scope: "global".to_string(),
                    target: "global".to_string(),
                    note: clean_note,
                },
                effective_cfg.max_history,
            );
            "global only".to_string()
        };
        let rendered = tl.render_bounded(MAX_FILE_BYTES)?;
        atomic_write_no_follow(&timeline_path, &rendered, TIMELINE_FILE_MODE)?;
        println!(
            "seeded timeline ({seeded_desc}) at {}: {}",
            format_date_utc(now),
            timeline_path.display()
        );
    } else if !existed {
        let rendered = tl.render_bounded(MAX_FILE_BYTES)?;
        atomic_write_no_follow(&timeline_path, &rendered, TIMELINE_FILE_MODE)?;
        println!("created timeline (0600): {}", timeline_path.display());
    } else {
        println!(
            "timeline already exists (kept): {}",
            timeline_path.display()
        );
    }

    Ok(())
}

/// Normalizes a config path supplied to `init`: preserves explicit `~/` prefixes when portable,
/// resolves relative paths against `cwd`, and canonicalizes existing directories/parents so OS
/// symlink prefixes (like macOS `/var -> /private/var`) do not trip `ensure_not_symlink`.
fn normalize_config_path(raw: &str, cwd: &Path, is_dir: bool) -> String {
    if raw == "~" || raw.starts_with("~/") {
        let expanded = expand_tilde(raw);
        let check_dir = if is_dir {
            Some(expanded.as_path())
        } else {
            parent_dir_of(&expanded)
        };
        // Keep `~/...` readable when the directory is not itself a symlink.
        if check_dir.is_some_and(|d| ensure_not_symlink(d).is_ok()) {
            return raw.to_string();
        }
    }
    let expanded = expand_tilde(raw);
    let abs = if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    };
    if is_dir {
        abs.canonicalize()
            .unwrap_or(abs)
            .to_string_lossy()
            .into_owned()
    } else if let (Some(parent), Some(name)) = (parent_dir_of(&abs), abs.file_name()) {
        let canon_parent = parent
            .canonicalize()
            .unwrap_or_else(|_| parent.to_path_buf());
        canon_parent.join(name).to_string_lossy().into_owned()
    } else {
        abs.to_string_lossy().into_owned()
    }
}

#[derive(Serialize)]
struct DoctorCheck {
    name: &'static str,
    ok: bool,
    detail: String,
}

#[derive(Serialize)]
struct DoctorReport {
    ok: bool,
    version: &'static str,
    checks: Vec<DoctorCheck>,
}

fn handle_doctor(args: &[String], mut config_arg: Option<String>) -> Result<(), String> {
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!("Usage: agy-audit doctor [--json] [--config <path>]");
                return Ok(());
            }
            "--config" => {
                config_arg = Some(next_val_flag_safe(args, &mut i, "--config")?.to_string());
            }
            "--json" => as_json = true,
            other => return Err(format!("unknown flag for doctor: {other}")),
        }
        i += 1;
    }

    let mut checks = Vec::new();
    let (cfg_path, explicit) = resolve_config_path(config_arg.as_deref())?;
    let cfg = match load_config(&cfg_path, explicit) {
        Ok((c, exists)) => {
            let perm_issue = if exists {
                check_private_mode(&cfg_path)
            } else {
                None
            };
            checks.push(DoctorCheck {
                name: "config",
                ok: perm_issue.is_none(),
                detail: if let Some(warn) = perm_issue {
                    format!("{} ({warn})", cfg_path.display())
                } else if exists {
                    format!(
                        "{} (interval={}d, roots={})",
                        cfg_path.display(),
                        c.interval_days,
                        c.workspace_roots.len()
                    )
                } else {
                    format!(
                        "{} (using defaults; run `agy-audit init`)",
                        cfg_path.display()
                    )
                },
            });
            Some(c)
        }
        Err(e) => {
            checks.push(DoctorCheck {
                name: "config",
                ok: false,
                detail: e,
            });
            None
        }
    };

    if let Some(c) = cfg.as_ref() {
        let roots = c.expanded_workspace_roots();
        let missing: Vec<String> = roots
            .iter()
            .filter(|r| !r.is_dir())
            .map(|r| r.to_string_lossy().into_owned())
            .collect();
        checks.push(DoctorCheck {
            name: "workspace_roots",
            ok: missing.is_empty(),
            detail: if roots.is_empty() {
                "unrestricted (empty list)".to_string()
            } else if missing.is_empty() {
                format!("{} root(s) present", roots.len())
            } else {
                format!("missing root(s): {}", missing.join(", "))
            },
        });

        let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let proj = resolve_project(&cwd, c);
        match c.resolve_timeline_path(
            proj.as_ref().map(|p| p.main_root.as_path()),
            proj.as_ref().and_then(|p| p.matched_root.as_deref()),
        ) {
            Ok(tp) => {
                let parent_res = match parent_dir_of(&tp) {
                    Some(p) if !p.is_dir() => {
                        Err(format!("parent directory does not exist: {}", p.display()))
                    }
                    Some(p) => ensure_not_symlink(p),
                    None => Err(format!("missing parent directory for {}", tp.display())),
                };
                let lock_res = lock_path_for(&tp).and_then(|lp| ensure_not_symlink(&lp));
                let now = now_epoch_secs().unwrap_or(0);
                let combined = parent_res
                    .and(lock_res)
                    .and_then(|()| ensure_not_symlink(&tp))
                    .and_then(|()| load_or_new_timeline(&tp, now, c.interval_days));
                match combined {
                    Ok((tl, true)) => checks.push(DoctorCheck {
                        name: "timeline",
                        ok: true,
                        detail: format!(
                            "{} (projects={}, history={})",
                            tp.display(),
                            tl.projects.len(),
                            tl.history.len()
                        ),
                    }),
                    Ok((_, false)) => checks.push(DoctorCheck {
                        name: "timeline",
                        ok: true,
                        detail: format!("{} (not created yet; parent ready)", tp.display()),
                    }),
                    Err(e) => checks.push(DoctorCheck {
                        name: "timeline",
                        ok: false,
                        detail: e,
                    }),
                }
            }
            Err(e) => checks.push(DoctorCheck {
                name: "timeline",
                ok: false,
                detail: e,
            }),
        }
    }

    if let Some(cfg_dir) = resolve_agy_config_dir() {
        let hooks = cfg_dir
            .join("plugins")
            .join("agy-context-audit")
            .join("hooks.json");
        let bin = cfg_dir
            .join("plugins")
            .join("agy-context-audit")
            .join("bin")
            .join("agy-audit");
        if hooks.is_file() {
            let exec_ok = is_executable_file(&bin);
            checks.push(DoctorCheck {
                name: "installed_plugin",
                ok: exec_ok,
                detail: format!(
                    "{} (bin_present={}, executable={})",
                    hooks.display(),
                    bin.is_file(),
                    exec_ok
                ),
            });
        } else {
            checks.push(DoctorCheck {
                name: "installed_plugin",
                ok: true,
                detail: "not installed in agy plugins dir yet".to_string(),
            });
        }
    }

    let all_ok = checks.iter().all(|c| c.ok);
    let report = DoctorReport {
        ok: all_ok,
        version: VERSION,
        checks,
    };

    if as_json {
        let out = serde_json::to_string_pretty(&report)
            .map_err(|e| format!("failed serializing JSON: {e}"))?;
        println!("{out}");
    } else {
        for c in &report.checks {
            let tag = if c.ok { "[OK]  " } else { "[FAIL]" };
            println!("{tag} {:<16} {}", c.name, c.detail);
        }
    }

    if all_ok {
        Ok(())
    } else {
        Err("one or more doctor checks failed".to_string())
    }
}

fn check_private_mode(path: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::symlink_metadata(path) {
            let mode = meta.permissions().mode() & 0o777;
            if (mode & 0o077) != 0 {
                return Some(format!(
                    "mode is {mode:04o}, expected 0600 (chmod 600 {})",
                    path.display()
                ));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn next_val_flag_safe<'a>(
    args: &'a [String],
    idx: &mut usize,
    flag: &str,
) -> Result<&'a str, String> {
    let next = *idx + 1;
    let val = args
        .get(next)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing value for {flag}"))?;
    if val.starts_with("--") {
        return Err(format!("missing value for {flag} (got flag {val:?})"));
    }
    *idx = next;
    Ok(val.as_str())
}

fn next_val_raw<'a>(args: &'a [String], idx: &mut usize, flag: &str) -> Result<&'a str, String> {
    let next = *idx + 1;
    let val = args
        .get(next)
        .ok_or_else(|| format!("missing value for {flag}"))?;
    *idx = next;
    Ok(val.as_str())
}

fn resolve_cwd(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    let base = env::current_dir().map_err(|e| format!("failed to read current dir: {e}"))?;
    match explicit {
        Some(p) if p.is_absolute() => Ok(p),
        Some(p) => Ok(base.join(p)),
        None => Ok(base),
    }
}

fn format_age(days: Option<i64>) -> String {
    match days {
        Some(d) => format!("{d}d ago"),
        None => "never".to_string(),
    }
}
