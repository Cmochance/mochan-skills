//! CLI entry point for `agents-sync-probe`.
//! Accepts `startup-sync | sync-now | manual-sync`, reads bounded JSON from stdin,
//! and emits a single-line JSON `ProbeResponse` to stdout.

use agents_sync_probe::config::ProbeResponse;

#[cfg(not(windows))]
use agents_sync_probe::config::ProbeRequest;
#[cfg(not(windows))]
use agents_sync_probe::orca_send::OrcaCliSender;
#[cfg(not(windows))]
use agents_sync_probe::{ProbeCommand, execute_request};
#[cfg(not(windows))]
use std::io::Read;

#[cfg(not(windows))]
const MAX_STDIN_BYTES: usize = 65_536;

fn emit(resp: &ProbeResponse) {
    match serde_json::to_string(resp) {
        Ok(line) => println!("{line}"),
        Err(_) => println!(r#"{{"ok":false,"errorCode":"serialize_failed","retryable":false}}"#),
    }
}

fn main() {
    #[cfg(windows)]
    {
        let resp = ProbeResponse::error(
            "unsupported_platform",
            "agents-sync requires macOS or Linux",
            false,
        );
        emit(&resp);
        return;
    }

    #[cfg(not(windows))]
    {
        let mut args = std::env::args().skip(1);
        let Some(cmd_raw) = args.next() else {
            emit(&ProbeResponse::error(
                "invalid_command",
                "expected startup-sync | sync-now | manual-sync",
                false,
            ));
            return;
        };
        let Some(cmd) = ProbeCommand::parse(&cmd_raw) else {
            emit(&ProbeResponse::error(
                "invalid_command",
                format!("unknown command: {cmd_raw}"),
                false,
            ));
            return;
        };

        let mut buf = Vec::new();
        let mut limited = std::io::stdin().take((MAX_STDIN_BYTES as u64) + 1);
        if let Err(e) = limited.read_to_end(&mut buf) {
            emit(&ProbeResponse::error(
                "stdin_read_failed",
                format!("failed reading stdin: {e}"),
                false,
            ));
            return;
        }
        if buf.len() > MAX_STDIN_BYTES {
            emit(&ProbeResponse::error(
                "stdin_too_large",
                "stdin JSON exceeded 64 KiB limit",
                false,
            ));
            return;
        }

        let req: ProbeRequest = match serde_json::from_slice(&buf) {
            Ok(r) => r,
            Err(e) => {
                emit(&ProbeResponse::error(
                    "invalid_request_json",
                    format!("invalid request JSON: {e}"),
                    false,
                ));
                return;
            }
        };

        let sender = OrcaCliSender::default();
        let resp = execute_request(cmd, &req, &sender);
        emit(&resp);
    }
}
