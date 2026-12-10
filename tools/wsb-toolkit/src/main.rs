//! wsb-toolkit: host command line of the wsb-bridge toolkit. Needs
//! `wsb-agent.exe` in the same directory (copied into each session).

#![cfg(windows)]

mod cli;

fn main() {
    let code = cli::run(std::env::args().skip(1).collect());
    std::process::exit(code);
}
