//! Command-line parser and human/JSON formatters for `app-pitfalls`.

use std::io;
use std::time::Duration;

use serde::Serialize;

use crate::config::{expand_tilde, read_regular_file_bounded, resolve_paths};
use crate::doctor::{DoctorOptions, DoctorReport, HostProbe, run_doctor};
use crate::model::{LLMS_MAX_LINES, PitfallEntry};
use crate::search::{DEFAULT_LIMIT, FindOptions, MAX_LIMIT, find_entries, show_entry};
use crate::store::{
    DEFAULT_LOCK_ATTEMPTS, DEFAULT_LOCK_RETRY_MS, LayerFilter, MAX_ADD_INPUT_BYTES,
    MAX_BUILTIN_INDEX_BYTES, MAX_LLMS_BYTES, MAX_OVERLAY_BYTES, PromoteOptions, StdRenameOps,
    append_local_entry_with_limits, load_store_snapshot, promote_local_entry_with_ops,
    read_bounded_reader,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn help_text() -> String {
    format!(
        "app-pitfalls {VERSION} — External app background invocation pitfalls KB & macOS doctor\n\n\
USAGE:\n\
  app-pitfalls [--root <dir>] [--local-dir <dir>] <subcommand> [options]\n\n\
SUBCOMMANDS:\n\
  status [--root <dir>] [--local-dir <dir>] [--json]\n\
  find [query...] [--app <app>] [--tool <tool>] [--layer builtin|local|all] [--limit <n>] [--json]\n\
  show <id> [--layer builtin|local|all] [--json]\n\
  add (--from-json <file> | --stdin) [--overwrite] [--json]\n\
  promote <id> --repo-root <dir> [--dry-run] [--in-l0 <true|false>] [--prune-local] [--json]\n\
  doctor [--app <bundleId-or-alias>] [--unhide] [--bench-lock <n>] [--json]\n\
  --help | --version\n"
    )
}

fn parse_layer(raw: &str) -> Result<LayerFilter, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "builtin" => Ok(LayerFilter::Builtin),
        "local" => Ok(LayerFilter::Local),
        "all" => Ok(LayerFilter::All),
        _ => Err(format!(
            "invalid_layer: '{raw}' (expected builtin|local|all)"
        )),
    }
}

fn parse_bool_flag(flag: &str, raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        _ => Err(format!(
            "invalid_bool: '{raw}' for {flag} (expected true|false)"
        )),
    }
}

fn next_val<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, String> {
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn next_path_val<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, String> {
    let raw = next_val(args, i, flag)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return Err(format!("missing value for {flag}"));
    }
    Ok(trimmed)
}

fn try_parse_common_path_flag(
    args: &[String],
    i: &mut usize,
    root: &mut Option<String>,
    local_dir: &mut Option<String>,
) -> Result<bool, String> {
    match args[*i].as_str() {
        "--root" => {
            *root = Some(next_path_val(args, i, "--root")?.to_string());
            Ok(true)
        }
        "--local-dir" => {
            *local_dir = Some(next_path_val(args, i, "--local-dir")?.to_string());
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn format_json<T: Serialize>(val: &T) -> (i32, String, String) {
    match serde_json::to_string_pretty(val) {
        Ok(mut s) => {
            s.push('\n');
            (0, s, String::new())
        }
        Err(e) => (1, String::new(), format!("json_error: {e}\n")),
    }
}

#[derive(Serialize)]
struct StatusOutput {
    builtin_root: String,
    builtin_source: String,
    local_dir: String,
    local_source: String,
    builtin_entries: usize,
    local_entries: usize,
    merged_entries: usize,
    llms_lines: usize,
    llms_budget: usize,
}

fn cmd_status(
    args: &[String],
    mut root: Option<String>,
    mut local_dir: Option<String>,
) -> (i32, String, String) {
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match try_parse_common_path_flag(args, &mut i, &mut root, &mut local_dir) {
            Ok(true) => {}
            Ok(false) => match args[i].as_str() {
                "--json" => json = true,
                other => return (2, String::new(), format!("unknown argument: {other}\n")),
            },
            Err(e) => return (2, String::new(), format!("{e}\n")),
        }
        i += 1;
    }

    let paths = match resolve_paths(root.as_deref(), local_dir.as_deref()) {
        Ok(p) => p,
        Err(e) => return (1, String::new(), format!("{e}\n")),
    };
    let snap = match load_store_snapshot(&paths) {
        Ok(s) => s,
        Err(e) => return (1, String::new(), format!("{e}\n")),
    };
    let llms_lines =
        match read_regular_file_bounded(&paths.builtin_root.join("llms.txt"), MAX_LLMS_BYTES) {
            Ok(s) => s.lines().count(),
            Err(e) => return (1, String::new(), format!("{e}\n")),
        };
    if llms_lines == 0 || llms_lines > LLMS_MAX_LINES {
        return (
            1,
            String::new(),
            format!(
                "llms_line_budget_violation: llms.txt has {llms_lines} lines (expected 1..={LLMS_MAX_LINES})\n"
            ),
        );
    }
    let merged_entries = snap.entries_for_layer(LayerFilter::All).len();

    let status = StatusOutput {
        builtin_root: paths.builtin_root.display().to_string(),
        builtin_source: paths.builtin_source,
        local_dir: paths.local_dir.display().to_string(),
        local_source: paths.local_source,
        builtin_entries: snap.builtin.len(),
        local_entries: snap.local.len(),
        merged_entries,
        llms_lines,
        llms_budget: LLMS_MAX_LINES,
    };

    if json {
        return format_json(&status);
    }

    let text = format!(
        "builtin_root : {} ({})\nlocal_dir    : {} ({})\nentries      : {} builtin, {} local, {} merged\nllms.txt     : {}/{} lines\n",
        status.builtin_root,
        status.builtin_source,
        status.local_dir,
        status.local_source,
        status.builtin_entries,
        status.local_entries,
        status.merged_entries,
        status.llms_lines,
        status.llms_budget
    );
    (0, text, String::new())
}

fn cmd_find(
    args: &[String],
    mut root: Option<String>,
    mut local_dir: Option<String>,
) -> (i32, String, String) {
    let mut app: Option<String> = None;
    let mut tool: Option<String> = None;
    let mut layer = LayerFilter::All;
    let mut limit = DEFAULT_LIMIT;
    let mut json = false;
    let mut terms: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match try_parse_common_path_flag(args, &mut i, &mut root, &mut local_dir) {
            Ok(true) => {}
            Ok(false) => match args[i].as_str() {
                "--app" => match next_val(args, &mut i, "--app") {
                    Ok(v) => app = Some(v.to_string()),
                    Err(e) => return (2, String::new(), format!("{e}\n")),
                },
                "--tool" => match next_val(args, &mut i, "--tool") {
                    Ok(v) => tool = Some(v.to_string()),
                    Err(e) => return (2, String::new(), format!("{e}\n")),
                },
                "--layer" => match next_val(args, &mut i, "--layer").and_then(parse_layer) {
                    Ok(v) => layer = v,
                    Err(e) => return (2, String::new(), format!("{e}\n")),
                },
                "--limit" => match next_val(args, &mut i, "--limit") {
                    Ok(v) => match v.parse::<usize>() {
                        Ok(n) if (1..=MAX_LIMIT).contains(&n) => limit = n,
                        _ => {
                            return (
                                2,
                                String::new(),
                                format!("invalid_limit: --limit must be in 1..={MAX_LIMIT}\n"),
                            );
                        }
                    },
                    Err(e) => return (2, String::new(), format!("{e}\n")),
                },
                "--json" => json = true,
                flag if flag.starts_with('-') => {
                    return (2, String::new(), format!("unknown argument: {flag}\n"));
                }
                word => terms.push(word.to_string()),
            },
            Err(e) => return (2, String::new(), format!("{e}\n")),
        }
        i += 1;
    }

    let paths = match resolve_paths(root.as_deref(), local_dir.as_deref()) {
        Ok(p) => p,
        Err(e) => return (1, String::new(), format!("{e}\n")),
    };
    let snap = match load_store_snapshot(&paths) {
        Ok(s) => s,
        Err(e) => return (1, String::new(), format!("{e}\n")),
    };

    let query = if terms.is_empty() {
        None
    } else {
        Some(terms.join(" "))
    };
    let hits = find_entries(
        &snap,
        &FindOptions {
            query,
            app,
            tool,
            layer,
            limit,
        },
    );

    if json {
        return format_json(&hits);
    }

    if hits.is_empty() {
        return (
            0,
            "No matching pitfalls found.\n".to_string(),
            String::new(),
        );
    }

    let mut out = String::new();
    for m in &hits {
        let layer_tag = match m.layer {
            crate::store::Layer::Builtin => "builtin",
            crate::store::Layer::Local if m.overrides_builtin => "local*",
            crate::store::Layer::Local => "local",
        };
        out.push_str(&format!(
            "- {} [{} | score={}] {}\n  {}\n",
            m.entry.id, layer_tag, m.score, m.entry.title, m.entry.summary
        ));
    }
    (0, out, String::new())
}

fn cmd_show(
    args: &[String],
    mut root: Option<String>,
    mut local_dir: Option<String>,
) -> (i32, String, String) {
    let mut layer = LayerFilter::All;
    let mut json = false;
    let mut id: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match try_parse_common_path_flag(args, &mut i, &mut root, &mut local_dir) {
            Ok(true) => {}
            Ok(false) => match args[i].as_str() {
                "--layer" => match next_val(args, &mut i, "--layer").and_then(parse_layer) {
                    Ok(v) => layer = v,
                    Err(e) => return (2, String::new(), format!("{e}\n")),
                },
                "--json" => json = true,
                flag if flag.starts_with('-') => {
                    return (2, String::new(), format!("unknown argument: {flag}\n"));
                }
                val if id.is_none() => id = Some(val.to_string()),
                other => return (2, String::new(), format!("unexpected argument: {other}\n")),
            },
            Err(e) => return (2, String::new(), format!("{e}\n")),
        }
        i += 1;
    }

    let Some(target_id) = id else {
        return (
            2,
            String::new(),
            "missing_id: usage: app-pitfalls show <id>\n".to_string(),
        );
    };
    let paths = match resolve_paths(root.as_deref(), local_dir.as_deref()) {
        Ok(p) => p,
        Err(e) => return (1, String::new(), format!("{e}\n")),
    };
    let snap = match load_store_snapshot(&paths) {
        Ok(s) => s,
        Err(e) => return (1, String::new(), format!("{e}\n")),
    };
    let Some(item) = show_entry(&snap, &target_id, layer) else {
        return (
            1,
            String::new(),
            format!("not_found: pitfall '{target_id}' not found\n"),
        );
    };

    if json {
        return format_json(&item);
    }

    let e = &item.entry;
    let mut out = format!(
        "# {} ({})\nLayer: {:?} (overrides_builtin={})\nVerified: {}\nApps: {}\nTools: {}\n\nSummary:\n  {}\n\nRoot Cause:\n  {}\n\nDiagnosis:\n",
        e.id,
        e.title,
        item.layer,
        item.overrides_builtin,
        e.verified_on,
        e.apps.join(", "),
        e.tools.join(", "),
        e.summary,
        e.root_cause
    );
    for step in &e.diagnosis {
        out.push_str(&format!("  - {step}\n"));
    }
    out.push_str("\nFix SOP:\n");
    for step in &e.fix_sop {
        out.push_str(&format!("  - {step}\n"));
    }
    out.push_str("\nAvoid:\n");
    for step in &e.avoid {
        out.push_str(&format!("  - {step}\n"));
    }
    (0, out, String::new())
}

#[derive(Serialize)]
struct AddOutput {
    id: String,
    replaced_local: bool,
    overlay_path: String,
}

fn cmd_add(
    args: &[String],
    mut root: Option<String>,
    mut local_dir: Option<String>,
) -> (i32, String, String) {
    let mut from_json: Option<String> = None;
    let mut from_stdin = false;
    let mut overwrite = false;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match try_parse_common_path_flag(args, &mut i, &mut root, &mut local_dir) {
            Ok(true) => {}
            Ok(false) => match args[i].as_str() {
                "--from-json" => match next_path_val(args, &mut i, "--from-json") {
                    Ok(v) => from_json = Some(v.to_string()),
                    Err(e) => return (2, String::new(), format!("{e}\n")),
                },
                "--stdin" => from_stdin = true,
                "--overwrite" => overwrite = true,
                "--json" => json = true,
                other => return (2, String::new(), format!("unknown argument: {other}\n")),
            },
            Err(e) => return (2, String::new(), format!("{e}\n")),
        }
        i += 1;
    }

    if from_json.is_some() == from_stdin {
        return (
            2,
            String::new(),
            "invalid_args: specify exactly one of --from-json <file> or --stdin\n".to_string(),
        );
    }

    let raw = if let Some(raw_path) = from_json.as_deref() {
        let path = match expand_tilde(raw_path) {
            Ok(p) => p,
            Err(e) => return (1, String::new(), format!("{e}\n")),
        };
        match read_regular_file_bounded(&path, MAX_ADD_INPUT_BYTES) {
            Ok(s) => s,
            Err(e) => return (1, String::new(), format!("{e}\n")),
        }
    } else {
        match read_bounded_reader(io::stdin().lock(), MAX_ADD_INPUT_BYTES) {
            Ok(s) => s,
            Err(e) => return (1, String::new(), format!("{e}\n")),
        }
    };

    let entry: PitfallEntry = match serde_json::from_str(&raw) {
        Ok(e) => e,
        Err(e) => return (1, String::new(), format!("invalid_entry_json: {e}\n")),
    };
    let entry_id = entry.id.clone();

    let paths = match resolve_paths(root.as_deref(), local_dir.as_deref()) {
        Ok(p) => p,
        Err(e) => return (1, String::new(), format!("{e}\n")),
    };

    let replaced_local = match append_local_entry_with_limits(
        &paths,
        entry,
        overwrite,
        MAX_OVERLAY_BYTES,
        DEFAULT_LOCK_ATTEMPTS,
        Duration::from_millis(DEFAULT_LOCK_RETRY_MS),
    ) {
        Ok(r) => r,
        Err(e) => return (1, String::new(), format!("{e}\n")),
    };

    let out = AddOutput {
        id: entry_id,
        replaced_local,
        overlay_path: paths.local_dir.join("overlay.json").display().to_string(),
    };
    if json {
        return format_json(&out);
    }
    (
        0,
        format!(
            "Saved '{}' into {} (replaced_local={})\n",
            out.id, out.overlay_path, out.replaced_local
        ),
        String::new(),
    )
}

fn cmd_promote(
    args: &[String],
    mut root: Option<String>,
    mut local_dir: Option<String>,
) -> (i32, String, String) {
    let mut repo_root: Option<String> = None;
    let mut id: Option<String> = None;
    let mut in_l0: Option<bool> = None;
    let mut prune_local = false;
    let mut dry_run = false;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match try_parse_common_path_flag(args, &mut i, &mut root, &mut local_dir) {
            Ok(true) => {}
            Ok(false) => match args[i].as_str() {
                "--repo-root" => match next_path_val(args, &mut i, "--repo-root") {
                    Ok(v) => repo_root = Some(v.to_string()),
                    Err(e) => return (2, String::new(), format!("{e}\n")),
                },
                "--in-l0" => match next_val(args, &mut i, "--in-l0")
                    .and_then(|v| parse_bool_flag("--in-l0", v))
                {
                    Ok(v) => in_l0 = Some(v),
                    Err(e) => return (2, String::new(), format!("{e}\n")),
                },
                "--prune-local" => prune_local = true,
                "--dry-run" => dry_run = true,
                "--json" => json = true,
                flag if flag.starts_with('-') => {
                    return (2, String::new(), format!("unknown argument: {flag}\n"));
                }
                val if id.is_none() => id = Some(val.to_string()),
                other => return (2, String::new(), format!("unexpected argument: {other}\n")),
            },
            Err(e) => return (2, String::new(), format!("{e}\n")),
        }
        i += 1;
    }

    let Some(target_id) = id else {
        return (
            2,
            String::new(),
            "missing_id: usage: app-pitfalls promote <id> --repo-root <dir>\n".to_string(),
        );
    };
    let Some(repo_dir) = repo_root else {
        return (
            2,
            String::new(),
            "repo_root_required: --repo-root <checkout_dir> is required for promote\n".to_string(),
        );
    };

    let repo_path = match expand_tilde(&repo_dir) {
        Ok(p) => p,
        Err(e) => return (1, String::new(), format!("{e}\n")),
    };
    let paths = match resolve_paths(root.as_deref(), local_dir.as_deref()) {
        Ok(p) => p,
        Err(e) => return (1, String::new(), format!("{e}\n")),
    };

    let outcome = match promote_local_entry_with_ops(
        &paths,
        &PromoteOptions {
            repo_root: &repo_path,
            id: &target_id,
            in_l0_override: in_l0,
            prune_local,
            dry_run,
            max_builtin_bytes: MAX_BUILTIN_INDEX_BYTES,
            max_overlay_bytes: MAX_OVERLAY_BYTES,
            lock_attempts: DEFAULT_LOCK_ATTEMPTS,
            lock_retry_delay: Duration::from_millis(DEFAULT_LOCK_RETRY_MS),
        },
        &StdRenameOps,
    ) {
        Ok(o) => o,
        Err(e) => return (1, String::new(), format!("{e}\n")),
    };

    if json {
        return format_json(&outcome);
    }
    let verb = if outcome.dry_run {
        "Dry-run promote"
    } else {
        "Promoted"
    };
    (
        0,
        format!(
            "{verb} '{}' -> {} & {} (in_l0={}, llms_lines={}, pruned_local={})\n",
            outcome.id,
            outcome.index_path,
            outcome.llms_path,
            outcome.in_l0,
            outcome.llms_lines,
            outcome.pruned_local
        ),
        String::new(),
    )
}

fn format_doctor_text(rep: &DoctorReport) -> String {
    let mut out = format!(
        "healthy      : {}\nkb_health    : {} (builtin={}, local={}, llms_lines={})\nscreen_lock  : {} (sac={:?}, notify_shield={:?}, notify_ui={:?})\n",
        rep.healthy,
        rep.kb_health.healthy,
        rep.kb_health.builtin_entries,
        rep.kb_health.local_entries,
        rep.kb_health.llms_lines,
        rep.screen_lock.status,
        rep.screen_lock.sac_shield_showing,
        rep.screen_lock.notify_shield_state,
        rep.screen_lock.notify_screen_lock_ui_state,
    );
    for err in &rep.kb_health.errors {
        out.push_str(&format!("  kb_error   : {err}\n"));
    }
    if let Some(bench) = &rep.bench_lock {
        out.push_str(&format!(
            "bench_lock   : n={} first={}us p50={}us p95={}us max={}us\n",
            bench.iterations, bench.first_call_us, bench.p50_us, bench.p95_us, bench.max_us
        ));
    }
    if let Some(vis) = &rep.app_visibility {
        out.push_str(&format!(
            "app_vis      : {} -> {} (pids={:?}, unhide_attempted={})\n",
            vis.target_bundle_id, vis.status, vis.pids, vis.unhide_attempted
        ));
    }
    out
}

fn cmd_doctor(
    args: &[String],
    mut root: Option<String>,
    mut local_dir: Option<String>,
) -> (i32, String, String) {
    let mut opts = DoctorOptions::default();
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match try_parse_common_path_flag(args, &mut i, &mut root, &mut local_dir) {
            Ok(true) => {}
            Ok(false) => match args[i].as_str() {
                "--app" => match next_val(args, &mut i, "--app") {
                    Ok(v) => opts.app = Some(v.to_string()),
                    Err(e) => return (2, String::new(), format!("{e}\n")),
                },
                "--unhide" => opts.unhide = true,
                "--bench-lock" => match next_val(args, &mut i, "--bench-lock") {
                    Ok(v) => match v.parse::<usize>() {
                        Ok(n) => opts.bench_lock = Some(n),
                        Err(_) => {
                            return (
                                2,
                                String::new(),
                                format!("invalid_bench_lock: '{v}' is not an integer\n"),
                            );
                        }
                    },
                    Err(e) => return (2, String::new(), format!("{e}\n")),
                },
                "--json" => json = true,
                other => return (2, String::new(), format!("unknown argument: {other}\n")),
            },
            Err(e) => return (2, String::new(), format!("{e}\n")),
        }
        i += 1;
    }

    let paths_res = resolve_paths(root.as_deref(), local_dir.as_deref());
    let paths_ref = match &paths_res {
        Ok(p) => Ok(p),
        Err(e) => Err(e.as_str()),
    };

    #[cfg(target_os = "macos")]
    let probe: &dyn HostProbe = &crate::macos_probe::MacOsHostProbe;
    #[cfg(not(target_os = "macos"))]
    let probe: &dyn HostProbe = &crate::doctor::UnsupportedHostProbe;

    match run_doctor(paths_ref, &opts, probe) {
        Err((code, msg)) => (code, String::new(), format!("{msg}\n")),
        Ok((code, rep)) => {
            if json {
                match serde_json::to_string_pretty(&rep) {
                    Ok(mut s) => {
                        s.push('\n');
                        (code, s, String::new())
                    }
                    Err(e) => (1, String::new(), format!("json_error: {e}\n")),
                }
            } else {
                (code, format_doctor_text(&rep), String::new())
            }
        }
    }
}

/// Dispatches CLI arguments and returns `(exit_code, stdout, stderr)`.
pub fn execute(args: &[String]) -> (i32, String, String) {
    let mut global_root: Option<String> = None;
    let mut global_local_dir: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match try_parse_common_path_flag(args, &mut i, &mut global_root, &mut global_local_dir) {
            Ok(true) => i += 1,
            Ok(false) => break,
            Err(e) => return (2, String::new(), format!("{e}\n")),
        }
    }

    let rest = &args[i..];
    let Some(first) = rest.first() else {
        return (0, help_text(), String::new());
    };
    match first.as_str() {
        "-h" | "--help" | "help" => (0, help_text(), String::new()),
        "-V" | "--version" => (0, format!("app-pitfalls {VERSION}\n"), String::new()),
        "status" => cmd_status(&rest[1..], global_root, global_local_dir),
        "find" => cmd_find(&rest[1..], global_root, global_local_dir),
        "show" => cmd_show(&rest[1..], global_root, global_local_dir),
        "add" => cmd_add(&rest[1..], global_root, global_local_dir),
        "promote" => cmd_promote(&rest[1..], global_root, global_local_dir),
        "doctor" => cmd_doctor(&rest[1..], global_root, global_local_dir),
        other => (
            2,
            String::new(),
            format!("unknown subcommand '{other}'. Run 'app-pitfalls --help'.\n"),
        ),
    }
}
