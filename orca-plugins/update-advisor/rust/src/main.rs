use std::io::Read;
use update_advisor_probe::{cli::execute, local_signals::LocalFiles, model::*, subprocess::System};
fn run() -> Res<serde_json::Value> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 2 {
        return Err("bad_command");
    }
    let mut buf = Vec::new();
    std::io::stdin()
        .take(65_537)
        .read_to_end(&mut buf)
        .map_err(|_| "bad_request")?;
    if buf.len() > 65_536 {
        return Err("bad_request");
    }
    let opts: Options = serde_json::from_slice(&buf).map_err(|_| "bad_request")?;
    execute(&args[1], &opts, &LocalFiles(&opts), &System)
}
fn main() {
    update_advisor_probe::subprocess::install_shutdown();
    match run() {
        Ok(v) => println!("{v}"),
        Err(e) => {
            println!("{}", serde_json::json!({"ok":false,"error":e}));
            std::process::exit(1)
        }
    }
}
