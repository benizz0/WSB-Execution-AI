//! Computes the build id shared by the host and the agent.
//!
//! The id is the package version plus a hash of every Rust source file of
//! the core, the agent and the host CLI, and of the lock file. Two
//! executables built from the same sources get the same id; the host
//! refuses an agent whose id differs (see `host::client::wait_handshake`).
//! `WSB_BUILD_ID` in the environment overrides the computed value.

use std::fs;
use std::path::{Path, PathBuf};

const SOURCES: &[&str] = &["src", "../agent/src", "../tools/wsb-toolkit/src"];
const FILES: &[&str] = &["Cargo.toml", "../Cargo.toml", "../Cargo.lock"];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let Ok(t) = e.file_type() else { continue };
        let p = e.path();
        // Never follow links: only plain directories and files count.
        if t.is_dir() {
            rust_files(&p, out);
        } else if t.is_file() && p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

fn fnv(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= b as u64;
        *h = h.wrapping_mul(0x100000001b3);
    }
}

fn main() {
    println!("cargo:rerun-if-env-changed=WSB_BUILD_ID");
    for s in SOURCES.iter().chain(FILES) {
        println!("cargo:rerun-if-changed={s}");
    }
    let id = match std::env::var("WSB_BUILD_ID") {
        Ok(v) if !v.is_empty() => v,
        _ => {
            let mut files = Vec::new();
            for s in SOURCES {
                rust_files(Path::new(s), &mut files);
            }
            files.extend(FILES.iter().map(PathBuf::from));
            files.sort();
            let mut h = 0xcbf29ce484222325u64;
            for f in &files {
                // Relative path with '/' so the id does not depend on where
                // the repository is checked out.
                fnv(&mut h, f.to_string_lossy().replace('\\', "/").as_bytes());
                if let Ok(data) = fs::read(f) {
                    // Line endings must not change the id (git autocrlf).
                    let data: Vec<u8> = data.into_iter().filter(|&b| b != b'\r').collect();
                    fnv(&mut h, &data);
                }
            }
            format!("{}-{h:016x}", std::env::var("CARGO_PKG_VERSION").unwrap())
        }
    };
    println!("cargo:rustc-env=WSB_BUILD_ID={id}");
}
