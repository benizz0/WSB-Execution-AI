//! The agent reports the build id of the core it was built with. This test
//! also makes `cargo test --workspace` build `wsb-agent.exe` next to
//! `wsb-toolkit.exe`, which the host integration tests need.

use std::process::Command;

#[test]
fn version_reports_build_id() {
    let out = Command::new(env!("CARGO_BIN_EXE_wsb-agent"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(out.status.success());
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(s.contains(wsb_core::BUILD_ID), "{s}");
}

#[test]
fn unknown_command_fails() {
    let out = Command::new(env!("CARGO_BIN_EXE_wsb-agent"))
        .arg("start")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
}
