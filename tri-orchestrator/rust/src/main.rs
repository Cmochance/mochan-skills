use std::env;
use std::io::{self, Read, Write};
use std::process::ExitCode;

use tri_readonly_guard::{Decision, evaluate_raw};

/// Cap stdin payload read to 4 MiB so oversized payloads fail closed without OOM/timeout.
const MAX_STDIN_BYTES: usize = 4 * 1024 * 1024;

fn main() -> ExitCode {
    let access_env = env::var("TRI_ORCHESTRATOR_ACCESS").ok();
    let child_env = env::var("TRI_ORCHESTRATOR_CHILD").ok();
    let is_readonly = access_env.as_deref() == Some("readonly");

    let mut raw = Vec::new();
    let decision = match io::stdin()
        .take((MAX_STDIN_BYTES + 1) as u64)
        .read_to_end(&mut raw)
    {
        Ok(_) if raw.len() > MAX_STDIN_BYTES => {
            if is_readonly {
                Decision::Deny("Read-only guard rejected oversized PreToolUse payload.".to_string())
            } else {
                Decision::Allow
            }
        }
        Ok(_) => evaluate_raw(&raw, access_env.as_deref(), child_env.as_deref()),
        Err(_) if is_readonly => {
            Decision::Deny("Read-only guard could not read PreToolUse payload.".to_string())
        }
        Err(_) => Decision::Allow,
    };

    let line = decision.to_json_line();
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(line.as_bytes());
    let _ = stdout.flush();
    ExitCode::SUCCESS
}
