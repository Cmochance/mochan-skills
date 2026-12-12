fn main() {
    std::process::exit(quota_bar_probe::run_cli(std::env::args().skip(1)));
}
