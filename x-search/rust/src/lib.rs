pub mod cli;
pub mod config;
pub mod error;
pub mod format;
pub mod isolation;
pub mod lease;
pub mod providers;
pub mod query;
pub mod state;

use std::collections::BTreeMap;
use std::path::Path;

use crate::cli::{Command, help_text, parse_args};
use crate::config::resolve_config;
use crate::error::SearchError;
use crate::format::maybe_spill_output;
use crate::providers::{CommandRunner, ProcessRunner, execute_search, run_doctor};
use crate::query::compose_x_query;

pub fn run_cli(args: &[String]) -> Result<String, SearchError> {
    let env_map: BTreeMap<String, String> = std::env::vars().collect();
    let binary_path = std::env::current_exe().ok();
    let runner = ProcessRunner;
    run_cli_with_runner(args, &env_map, binary_path.as_deref(), &runner)
}

pub fn run_cli_with_runner(
    args: &[String],
    env_map: &BTreeMap<String, String>,
    binary_path: Option<&Path>,
    runner: &dyn CommandRunner,
) -> Result<String, SearchError> {
    match parse_args(args)? {
        Command::Help => Ok(help_text().to_string()),
        Command::Version => Ok(format!("x-search {}\n", env!("CARGO_PKG_VERSION"))),
        Command::Doctor(opts) => {
            let cfg = resolve_config(opts.config_path.as_deref(), env_map, binary_path)?;
            run_doctor(&opts, &cfg, env_map, runner)
        }
        Command::Lease(cmd) => {
            let cfg = resolve_config(cmd.config_path(), env_map, binary_path)?;
            lease::run_lease(&cmd, &cfg, env_map)
        }
        Command::Search(req) => {
            let composed_query = compose_x_query(&req)?;
            if req.dry_run {
                let max_val = req.max.unwrap_or(config::DEFAULT_MAX_RESULTS);
                if req.json {
                    let payload = serde_json::json!({
                        "ok": true,
                        "dry_run": true,
                        "query": req.query,
                        "composed_query": composed_query,
                        "tab": req.tab.as_str(),
                        "max": max_val,
                    });
                    return Ok(format!(
                        "{}\n",
                        serde_json::to_string_pretty(&payload).unwrap_or_default()
                    ));
                }
                return Ok(format!(
                    "dry_run: true\ntab: {}\nmax: {max_val}\ncomposed_query: {composed_query}\n",
                    req.tab.as_str()
                ));
            }
            let cfg = resolve_config(req.config_path.as_deref(), env_map, binary_path)?;
            let report = execute_search(&req, &composed_query, &cfg, env_map, runner)?;
            maybe_spill_output(
                &report,
                req.json,
                cfg.inline_max_chars,
                &cfg.output_spill_dir,
            )
        }
    }
}
