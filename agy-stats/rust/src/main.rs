use std::env;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let code = agy_stats::cli::run_cli(&args);
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}
