use std::env;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let code = agy_wt::cli::run_cli(&args);
    ExitCode::from(code.clamp(0, 255) as u8)
}
