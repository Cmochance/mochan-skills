use std::io::{self, Read, Write};
use std::process::ExitCode;

use serde_json::{Value, json};
use worktree_guard::evaluate_payload;

const MAX_STDIN_BYTES: usize = 8 * 1024 * 1024;

fn emit_allow() -> ExitCode {
    let mut out = io::stdout().lock();
    let _ = out.write_all(b"{\"decision\": \"allow\"}\n");
    let _ = out.flush();
    ExitCode::SUCCESS
}

fn emit_deny(reason: &str) -> ExitCode {
    let payload = json!({
        "decision": "deny",
        "reason": reason,
    });
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{payload}");
    let _ = out.flush();
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let mut buf = Vec::new();
    if let Err(exc) = io::stdin()
        .take((MAX_STDIN_BYTES + 1) as u64)
        .read_to_end(&mut buf)
    {
        eprintln!("Warning: worktree-guard failed reading stdin: {exc}");
        return emit_allow();
    }
    if buf.len() > MAX_STDIN_BYTES {
        return emit_deny("worktree-guard payload exceeds 8 MiB limit; blocking for safety.");
    }

    let raw = match std::str::from_utf8(&buf) {
        Ok(s) => s,
        Err(exc) => {
            eprintln!("Warning: worktree-guard received non-UTF-8 stdin: {exc}");
            return emit_allow();
        }
    };
    if raw.trim().is_empty() {
        return emit_allow();
    }

    let parsed: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(exc) => {
            eprintln!("Warning: worktree-guard failed parsing JSON payload: {exc}");
            return emit_allow();
        }
    };
    let Some(payload) = parsed.as_object() else {
        return emit_allow();
    };

    let (allowed, reason) = evaluate_payload(payload, None);
    if allowed {
        emit_allow()
    } else {
        emit_deny(&reason)
    }
}
