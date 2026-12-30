use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let wants_json = args.iter().any(|a| a == "--json");
    match x_search::run_cli(&args) {
        Ok(out) => {
            print!("{out}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            let code = err.exit_code();
            if wants_json {
                let payload = match err {
                    x_search::error::SearchError::LeaseBusy {
                        ref holder,
                        remaining_secs,
                    } => serde_json::json!({
                        "ok": false,
                        "error": {
                            "code": err.error_code(),
                            "message": err.to_string(),
                            "holder": holder,
                            "remaining_secs": remaining_secs,
                        }
                    }),
                    _ => serde_json::json!({
                        "ok": false,
                        "error": {
                            "code": err.error_code(),
                            "message": err.to_string(),
                        }
                    }),
                };
                println!("{payload}");
            }
            eprintln!("error [{}]: {err}", err.error_code());
            ExitCode::from(u8::try_from(code).unwrap_or(1))
        }
    }
}
