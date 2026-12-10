//! wsb-bridge: drive a Windows Sandbox instance from the host through a
//! file-based transport (two append-only files on mapped folders).
//!
//! Layering:
//! - [`transport`]: byte stream over an append-only file (no framing).
//! - [`protocol`]: 16-byte header binary frames on top of the transport.
//! - [`guest`]: agent running inside the sandbox (process execution).
//! - [`host`]: CLI side (session lifecycle, `wsb.exe`, exec client).
//! - [`diagnostics`]: shared-folder probes and benchmarks.

#![cfg(windows)]

pub mod cli;
pub mod diagnostics;
pub mod guest;
pub mod host;
pub mod protocol;
pub mod transport;
pub mod win;
