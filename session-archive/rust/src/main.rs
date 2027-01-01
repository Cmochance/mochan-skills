use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match session_archive::cli::run_cli(&args) {
        Ok(out) => {
            if !out.is_empty() {
                println!("{out}");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            let code = err.exit_code();
            if args.iter().any(|a| a == "--json") {
                let payload = serde_json::json!({
                    "ok": false,
                    "error": err.to_string(),
                    "code": code,
                    "kind": err.kind_str(),
                });
                println!("{payload}");
            } else {
                eprintln!("error: {err}");
            }
            ExitCode::from(code as u8)
        }
    }
}
