use std::env;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let code = if args.is_empty() {
        agy_statusline::render::run_hot_path()
    } else {
        agy_statusline::cli::run_cli(&args)
    };
    ExitCode::from(code.clamp(0, 255) as u8)
}
