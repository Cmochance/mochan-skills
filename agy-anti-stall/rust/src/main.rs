use std::io::{self, Read, Write};
use std::process::ExitCode;

use agy_anti_stall::config::RuntimeEnv;
use agy_anti_stall::{HookOutput, evaluate_raw, raw_looks_like_pre_invocation};

/// Cap stdin payload read to 4 MiB so oversized hook payloads fail open without OOM/timeout.
const MAX_STDIN_BYTES: usize = 4 * 1024 * 1024;

fn main() -> ExitCode {
    let mut raw = Vec::new();
    let output = match io::stdin()
        .take((MAX_STDIN_BYTES + 1) as u64)
        .read_to_end(&mut raw)
    {
        Ok(_) if raw.len() > MAX_STDIN_BYTES => {
            eprintln!("Warning: anti-stall-guard skipped oversized hook payload (> 4 MiB)");
            if raw_looks_like_pre_invocation(&raw) {
                HookOutput::PreInvocationEmpty
            } else {
                HookOutput::Allow
            }
        }
        Ok(_) => {
            let env = RuntimeEnv::from_process_env();
            evaluate_raw(&raw, &env)
        }
        Err(err) => {
            eprintln!("Warning: anti-stall-guard failed reading stdin: {err}");
            if raw_looks_like_pre_invocation(&raw) {
                HookOutput::PreInvocationEmpty
            } else {
                HookOutput::Allow
            }
        }
    };

    let line = output.to_json_line();
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(line.as_bytes());
    let _ = stdout.flush();
    ExitCode::SUCCESS
}
