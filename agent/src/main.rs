//! wsb-agent: the guest side of the toolkit, copied into each sandbox
//! session by the host (`wsb-toolkit start`). Static executable, no DLL.
//!
//! Commands:
//! - `agent`: SYSTEM agent (process execution), started by `wsb exec`.
//! - `desktop-agent`: desktop agent in the user session (screen, input).
//! - `diag-guest`, `bench-echo`: guest ends of the diagnostics.

#![cfg(windows)]

mod cli;
mod guest;

// Shared modules, reachable as `crate::protocol` etc. from the guest code.
use wsb_core::{protocol, transport, win};

fn main() {
    let code = cli::run(std::env::args().skip(1).collect());
    std::process::exit(code);
}
