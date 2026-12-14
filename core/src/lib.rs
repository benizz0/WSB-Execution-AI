//! wsb-core: shared core of the wsb-bridge toolkit. Drives a Windows Sandbox
//! instance from the host through a file-based transport (two append-only
//! files on mapped folders).
//!
//! Layering:
//! - [`transport`]: byte stream over an append-only file (no framing).
//! - [`protocol`]: 16-byte header binary frames on top of the transport.
//! - [`host`]: host side (session lifecycle, `wsb.exe`, exec and desktop
//!   clients).
//! - [`diagnostics`]: shared-folder probes and benchmarks (host and guest
//!   ends).
//! - [`args`]: minimal command line parser shared by the executables.
//! - [`sha256`]: hash of the files the sandbox hands over through `rx\`.
//!
//! The guest agent lives in the `wsb-agent` crate, the host command line in
//! `wsb-toolkit`. Both link this crate statically.

#![cfg(windows)]

pub mod args;
pub mod diagnostics;
pub mod host;
pub mod protocol;
pub mod sha256;
pub mod transport;
pub mod win;

/// Identifier of this build, shared by every executable of the toolkit.
/// The host refuses an agent built from different sources.
pub const BUILD_ID: &str = env!("WSB_BUILD_ID");

/// File name of the guest agent, next to the host executable and inside
/// the session's agent folder.
pub const AGENT_EXE_NAME: &str = "wsb-agent.exe";
