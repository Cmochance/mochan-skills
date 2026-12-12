fn main() {
    let code = dot_bridge::cli::run_from_env();
    std::process::exit(code);
}
