//! CLI parser and entry point for `ar-route`.

use std::io::{self, Write};
use std::path::PathBuf;

use crate::diff::{DiffSource, load_diff, validate_git_range};
use crate::report::{format_r2_json, format_r2_text, format_route_json, format_route_text};
use crate::router::{ReviewTier, evaluate_r2_gate, route_diff};
use crate::scanner::scan_static_flags;

const USAGE: &str = "\
usage: ar-route [-h] [-V] [--mode {route,r2-check}] [-C DIR]
                [--range REVSPEC | --staged | --diff-file PATH]
                [--tier {quick,standard,thorough}]
                [--round N] [--prev-had-high] [--json]

Deterministic anti-noise diff router, 0-token static gate scanner, and R2 convergence decider.

options:
  -h, --help                      Show this help message and exit
  -V, --version                   Show version and exit
  --mode {route,r2-check}         Operation mode (default: route)
  -C, --repo DIR                  Git repository or worktree directory (default: .)
  --range REVSPEC                 Git diff revision range (e.g. main...HEAD, HEAD~1..HEAD)
  --staged                        Inspect staged diff (git diff --cached)
  --diff-file PATH                Read unified diff from file (or '-' for stdin)
  --tier {quick,standard,thorough}
                                  Override recommended review tier (route mode)
  --round N                       Completed review round number for r2-check (default: 1)
  --prev-had-high                 Indicate prior round had BLOCKER/HIGH finding (r2-check)
  --json                          Output structured JSON";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Route,
    R2Check,
}

#[derive(Debug, Clone)]
struct CliArgs {
    mode: Mode,
    repo: PathBuf,
    source: DiffSource,
    tier_override: Option<ReviewTier>,
    round: u32,
    prev_had_high: bool,
    json: bool,
}

pub fn run<I, S>(args: I) -> u8
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let raw: Vec<String> = args.into_iter().map(Into::into).collect();
    match parse_args(&raw) {
        Ok(ParseOutcome::Help) => {
            let _ = writeln!(io::stdout().lock(), "{USAGE}");
            0
        }
        Ok(ParseOutcome::Version) => {
            let _ = writeln!(
                io::stdout().lock(),
                "ar-route {}",
                env!("CARGO_PKG_VERSION")
            );
            0
        }
        Ok(ParseOutcome::Run(cfg)) => execute(&cfg),
        Err(msg) => {
            let _ = writeln!(io::stderr().lock(), "ar-route: error: {msg}");
            2
        }
    }
}

enum ParseOutcome {
    Help,
    Version,
    Run(CliArgs),
}

fn parse_args(args: &[String]) -> Result<ParseOutcome, String> {
    let mut mode = Mode::Route;
    let mut repo = PathBuf::from(".");
    let mut source: Option<DiffSource> = None;
    let mut tier_override: Option<ReviewTier> = None;
    let mut round: u32 = 1;
    let mut prev_had_high = false;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "-h" | "--help" => return Ok(ParseOutcome::Help),
            "-V" | "--version" => return Ok(ParseOutcome::Version),
            "--staged" => {
                set_source(&mut source, DiffSource::Staged)?;
            }
            "--prev-had-high" => {
                prev_had_high = true;
            }
            "--json" => {
                json = true;
            }
            "--mode" => {
                let val = next_val(args, &mut i, "--mode")?;
                mode = parse_mode(val)?;
            }
            "-C" | "--repo" => {
                let val = next_val(args, &mut i, arg)?;
                repo = PathBuf::from(val);
            }
            "--range" => {
                let val = next_val(args, &mut i, "--range")?;
                validate_git_range(val)?;
                set_source(&mut source, DiffSource::Range(val.to_string()))?;
            }
            "--diff-file" => {
                let val = next_val(args, &mut i, "--diff-file")?;
                set_source(&mut source, DiffSource::File(val.to_string()))?;
            }
            "--tier" => {
                let val = next_val(args, &mut i, "--tier")?;
                tier_override = Some(ReviewTier::parse_override(val).ok_or_else(|| {
                    format!("invalid --tier '{val}' (expected quick|standard|thorough)")
                })?);
            }
            "--round" => {
                let val = next_val(args, &mut i, "--round")?;
                let parsed: u32 = val
                    .parse()
                    .map_err(|_| format!("invalid --round '{val}' (expected positive integer)"))?;
                if parsed == 0 {
                    return Err("--round must be >= 1".to_string());
                }
                round = parsed;
            }
            other => {
                if let Some((flag, val)) = other.split_once('=') {
                    match flag {
                        "--mode" => mode = parse_mode(val)?,
                        "--repo" => repo = PathBuf::from(val),
                        "--range" => {
                            validate_git_range(val)?;
                            set_source(&mut source, DiffSource::Range(val.to_string()))?;
                        }
                        "--diff-file" => {
                            set_source(&mut source, DiffSource::File(val.to_string()))?;
                        }
                        "--tier" => {
                            tier_override =
                                Some(ReviewTier::parse_override(val).ok_or_else(|| {
                                    format!(
                                        "invalid --tier '{val}' (expected quick|standard|thorough)"
                                    )
                                })?);
                        }
                        "--round" => {
                            let parsed: u32 = val.parse().map_err(|_| {
                                format!("invalid --round '{val}' (expected positive integer)")
                            })?;
                            if parsed == 0 {
                                return Err("--round must be >= 1".to_string());
                            }
                            round = parsed;
                        }
                        _ => return Err(format!("unrecognized argument: {other}")),
                    }
                } else {
                    return Err(format!("unrecognized argument: {other}"));
                }
            }
        }
        i += 1;
    }

    Ok(ParseOutcome::Run(CliArgs {
        mode,
        repo,
        source: source.unwrap_or(DiffSource::WorkingTree),
        tier_override,
        round,
        prev_had_high,
        json,
    }))
}

fn next_val<'a>(args: &'a [String], idx: &mut usize, flag: &str) -> Result<&'a str, String> {
    *idx += 1;
    args.get(*idx)
        .map(String::as_str)
        .ok_or_else(|| format!("argument {flag}: expected one value"))
}

fn set_source(slot: &mut Option<DiffSource>, src: DiffSource) -> Result<(), String> {
    if slot.is_some() {
        return Err("only one of --range, --staged, or --diff-file may be specified".to_string());
    }
    *slot = Some(src);
    Ok(())
}

fn parse_mode(s: &str) -> Result<Mode, String> {
    match s {
        "route" => Ok(Mode::Route),
        "r2-check" => Ok(Mode::R2Check),
        _ => Err(format!("invalid --mode '{s}' (expected route|r2-check)")),
    }
}

fn execute(cfg: &CliArgs) -> u8 {
    let summary = match load_diff(&cfg.repo, &cfg.source) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(io::stderr().lock(), "ar-route: {e}");
            return 1;
        }
    };
    let scan = scan_static_flags(&summary);
    let output = match cfg.mode {
        Mode::Route => {
            let decision = route_diff(&summary, &scan, cfg.tier_override);
            if cfg.json {
                format_route_json(&summary, &scan, &decision)
            } else {
                format_route_text(&summary, &scan, &decision)
            }
        }
        Mode::R2Check => {
            let decision = evaluate_r2_gate(&summary, &scan, cfg.round, cfg.prev_had_high);
            if cfg.json {
                format_r2_json(&summary, &scan, &decision)
            } else {
                format_r2_text(&summary, &scan, &decision)
            }
        }
    };
    let _ = write!(io::stdout().lock(), "{output}");
    if !output.ends_with('\n') {
        let _ = writeln!(io::stdout().lock());
    }
    0
}
