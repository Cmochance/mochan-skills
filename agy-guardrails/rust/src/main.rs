use std::io::{self, Read};
use std::process::ExitCode;

use serde_json::{Value, json};

use agy_guardrails::{MAX_STDIN_BYTES, evaluate_payload};

fn emit_allow() -> ExitCode {
    println!("{{\"decision\":\"allow\"}}");
    ExitCode::SUCCESS
}

fn emit_deny(reason: &str) -> ExitCode {
    println!(
        "{}",
        json!({
            "decision": "deny",
            "reason": reason
        })
    );
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let mut buf = Vec::new();
    let mut limited = io::stdin().take((MAX_STDIN_BYTES + 1) as u64);
    if let Err(e) = limited.read_to_end(&mut buf) {
        return emit_deny(&format!(
            "agy-guardrails failed reading stdin ({e}); failing closed."
        ));
    }
    if buf.len() > MAX_STDIN_BYTES {
        return emit_deny(&format!(
            "agy-guardrails input exceeded {MAX_STDIN_BYTES} bytes; refusing to bypass safety guard."
        ));
    }
    let raw = String::from_utf8_lossy(&buf);
    if raw.trim().is_empty() {
        return emit_allow();
    }
    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            return emit_deny(&format!(
                "agy-guardrails received invalid JSON hook payload ({e}); failing closed."
            ));
        }
    };
    let Some(obj) = parsed.as_object() else {
        return emit_deny("agy-guardrails hook payload must be a JSON object.");
    };

    let (ok, reason) = evaluate_payload(obj);
    if ok { emit_allow() } else { emit_deny(&reason) }
}
