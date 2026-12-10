fn main() {
    let code = wsb_bridge::cli::run(std::env::args().skip(1).collect());
    std::process::exit(code);
}
