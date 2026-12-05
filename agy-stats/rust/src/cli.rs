//! Command-line argument parsing and entrypoint for `agy-stats`.

use std::io::{self, Write};
use std::path::PathBuf;

use crate::ansi::MAX_RENDER_WIDTH;
use crate::render::{MAX_RENDER_WEEKS, RenderOptions, render_report};
use crate::skills::{collect_asset_usage, render_skills_report};
use crate::tui::{InteractiveConfig, is_tty_fd, run_interactive};
use crate::usage::{METRICS, collect_usage, default_data_dir, expand_tilde, load_quota_snapshot};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliArgs {
    pub data_dir: Option<PathBuf>,
    pub days: Option<i64>,
    pub weeks: usize,
    pub width: Option<usize>,
    pub metric: String,
    pub by_model: bool,
    pub exact_models: bool,
    pub exclude_subagents: bool,
    pub project: String,
    pub json: bool,
    pub skills: bool,
    pub with_interactive: bool,
    pub show_help: bool,
}

impl Default for CliArgs {
    fn default() -> Self {
        Self {
            data_dir: None,
            days: None,
            weeks: 26,
            width: None,
            metric: "tokens".to_string(),
            by_model: false,
            exact_models: false,
            exclude_subagents: false,
            project: String::new(),
            json: false,
            skills: false,
            with_interactive: false,
            show_help: false,
        }
    }
}

pub fn usage_text() -> &'static str {
    "usage: agy-stats [-h] [--data-dir DATA_DIR] [--days DAYS] [--weeks WEEKS]\n\
     \x20                [--width WIDTH]\n\
     \x20                [--metric {tokens,all-tokens,messages,steps,tools}]\n\
     \x20                [--by-model] [--exact-models] [--exclude-subagents]\n\
     \x20                [--project PROJECT] [--skills] [--json] [--with-interactive]\n\n\
     Render Claude Code-style Antigravity CLI usage heatmap and model breakdown.\n\n\
     options:\n\
     \x20 -h, --help            show this help message and exit\n\
     \x20 --data-dir DATA_DIR   Override Antigravity CLI data directory\n\
     \x20 --days DAYS           Only include the last N days\n\
     \x20 --weeks WEEKS         Max weeks to display in heatmap (default: 26)\n\
     \x20 --width WIDTH         Override render width in columns (default: auto-detect)\n\
     \x20 --metric METRIC       Heatmap & sort metric (default: tokens)\n\
     \x20 --by-model            Show per-model weekly square distribution rows\n\
     \x20 --exact-models        Show raw model IDs instead of model families\n\
     \x20 --exclude-subagents   Exclude child subagent conversations\n\
     \x20 --project PROJECT     Filter conversations by workspace path substring\n\
     \x20 --skills              Show 7d/30d Skill, MCP tool, and Subagent usage stocktake\n\
     \x20 --json                Output aggregated stats as JSON\n\
     \x20 --with-interactive    Run interactive TUI mode (requires a TTY)"
}

fn split_flag(arg: &str) -> (&str, Option<&str>) {
    if arg.starts_with('-')
        && let Some(eq) = arg.find('=')
    {
        (&arg[..eq], Some(&arg[eq + 1..]))
    } else {
        (arg, None)
    }
}

fn take_value<'a>(
    args: &'a [String],
    i: &mut usize,
    flag: &str,
    inline_val: Option<&'a str>,
) -> Result<&'a str, String> {
    if let Some(v) = inline_val {
        return Ok(v);
    }
    if *i + 1 < args.len() {
        *i += 1;
        Ok(args[*i].as_str())
    } else {
        Err(format!(
            "agy-stats: error: argument {flag}: expected one argument"
        ))
    }
}

fn reject_bool_val(flag: &str, inline_val: Option<&str>) -> Result<(), String> {
    if let Some(v) = inline_val {
        Err(format!(
            "agy-stats: error: argument {flag}: ignored explicit argument {v:?}"
        ))
    } else {
        Ok(())
    }
}

/// Parse CLI arguments into `CliArgs` (matching Python `argparse` validation & error semantics).
pub fn parse_args(args: &[String]) -> Result<CliArgs, String> {
    let mut out = CliArgs::default();
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            if i + 1 < args.len() {
                return Err(format!(
                    "agy-stats: error: unrecognized arguments: {}",
                    args[i + 1..].join(" ")
                ));
            }
            break;
        }
        let (flag, inline_val) = split_flag(arg);
        match flag {
            "-h" | "--help" => {
                reject_bool_val(flag, inline_val)?;
                out.show_help = true;
                return Ok(out);
            }
            "--data-dir" => {
                let v = take_value(args, &mut i, flag, inline_val)?;
                out.data_dir = Some(expand_tilde(v));
            }
            "--days" => {
                let v = take_value(args, &mut i, flag, inline_val)?;
                let n = v.parse::<i64>().map_err(|_| {
                    format!("agy-stats: error: argument --days: invalid int value: {v:?}")
                })?;
                out.days = Some(n);
            }
            "--weeks" => {
                let v = take_value(args, &mut i, flag, inline_val)?;
                let n = v.parse::<i64>().map_err(|_| {
                    format!("agy-stats: error: argument --weeks: invalid int value: {v:?}")
                })?;
                out.weeks = usize::try_from(n.clamp(1, MAX_RENDER_WEEKS as i64)).unwrap_or(26);
            }
            "--width" => {
                let v = take_value(args, &mut i, flag, inline_val)?;
                let n = v.parse::<i64>().map_err(|_| {
                    format!("agy-stats: error: argument --width: invalid int value: {v:?}")
                })?;
                if n <= 0 {
                    return Err(format!(
                        "agy-stats: error: argument --width: must be a positive integer: {v:?}"
                    ));
                }
                out.width = Some(
                    usize::try_from(n.min(MAX_RENDER_WIDTH as i64)).unwrap_or(MAX_RENDER_WIDTH),
                );
            }
            "--metric" => {
                let v = take_value(args, &mut i, flag, inline_val)?;
                if !METRICS.contains(&v) {
                    return Err(format!(
                        "agy-stats: error: argument --metric: invalid choice: {v:?} (choose from {})",
                        METRICS.join(", ")
                    ));
                }
                out.metric = v.to_string();
            }
            "--by-model" => {
                reject_bool_val(flag, inline_val)?;
                out.by_model = true;
            }
            "--exact-models" => {
                reject_bool_val(flag, inline_val)?;
                out.exact_models = true;
            }
            "--exclude-subagents" => {
                reject_bool_val(flag, inline_val)?;
                out.exclude_subagents = true;
            }
            "--project" => {
                let v = take_value(args, &mut i, flag, inline_val)?;
                out.project = v.to_string();
            }
            "--json" => {
                reject_bool_val(flag, inline_val)?;
                out.json = true;
            }
            "--skills" => {
                reject_bool_val(flag, inline_val)?;
                out.skills = true;
            }
            "--with-interactive" => {
                reject_bool_val(flag, inline_val)?;
                out.with_interactive = true;
            }
            other => {
                return Err(format!("agy-stats: error: unrecognized argument: {other}"));
            }
        }
        i += 1;
    }

    Ok(out)
}

pub fn run_cli(args: &[String]) -> i32 {
    let parsed = match parse_args(args) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    if parsed.show_help {
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{}", usage_text());
        return 0;
    }

    let data_dir = parsed.data_dir.unwrap_or_else(default_data_dir);

    if parsed.skills {
        let asset_stats = collect_asset_usage(
            &data_dir,
            parsed.exclude_subagents,
            &parsed.project,
            parsed.days,
        );
        if parsed.json {
            match serde_json::to_string_pretty(&asset_stats.to_json()) {
                Ok(s) => {
                    let mut out = io::stdout().lock();
                    let _ = writeln!(out, "{s}");
                    return 0;
                }
                Err(e) => {
                    eprintln!("agy-stats: failed to serialize JSON: {e}");
                    return 1;
                }
            }
        }
        let rendered = render_skills_report(&asset_stats, parsed.width);
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{rendered}");
        return 0;
    }

    if parsed.json {
        let stats = collect_usage(
            &data_dir,
            parsed.exclude_subagents,
            &parsed.project,
            parsed.exact_models,
            parsed.days,
        );
        match serde_json::to_string_pretty(&stats.to_json()) {
            Ok(s) => {
                let mut out = io::stdout().lock();
                let _ = writeln!(out, "{s}");
                0
            }
            Err(e) => {
                eprintln!("agy-stats: failed to serialize JSON: {e}");
                1
            }
        }
    } else if parsed.with_interactive {
        if !(is_tty_fd(libc::STDIN_FILENO) && is_tty_fd(libc::STDOUT_FILENO)) {
            eprintln!(
                "agy-stats: --with-interactive requires an interactive TTY (stdin and stdout must be TTYs)."
            );
            return 1;
        }
        run_interactive(&InteractiveConfig {
            data_dir: &data_dir,
            initial_metric: &parsed.metric,
            weeks: parsed.weeks,
            by_model: parsed.by_model,
            exact_models: parsed.exact_models,
            exclude_subagents: parsed.exclude_subagents,
            project: &parsed.project,
            days: parsed.days,
            width: parsed.width,
        })
    } else {
        let stats = collect_usage(
            &data_dir,
            parsed.exclude_subagents,
            &parsed.project,
            parsed.exact_models,
            parsed.days,
        );
        let quota = load_quota_snapshot(&data_dir);
        let rendered = render_report(
            &stats,
            &RenderOptions {
                metric: &parsed.metric,
                weeks: parsed.weeks,
                by_model: parsed.by_model,
                exact_models: parsed.exact_models,
                exclude_subagents: parsed.exclude_subagents,
                quota_snapshot: quota.as_ref(),
                interactive_hint: false,
                width: parsed.width,
                today_override: None,
            },
        );
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{rendered}");
        0
    }
}
