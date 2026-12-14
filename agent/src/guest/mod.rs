//! Guest side: the agent running inside Windows Sandbox.

pub mod agent;
pub mod desktop;
pub mod export;
pub mod process;
pub mod staged;

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Maximum size of the agent log file (the log lives in the writable folder).
const MAX_LOG_SIZE: u64 = 1024 * 1024;

static LOG: Mutex<Option<File>> = Mutex::new(None);

pub fn init_log(path: &Path) {
    if let Ok(f) = OpenOptions::new().create(true).append(true).open(path) {
        *LOG.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }
}

/// Log a line to stderr and, if configured, to the size-capped log file.
pub fn log(msg: &str) {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let line = format!("[{ts}] agent[{}]: {msg}\n", std::process::id());
    let _ = std::io::stderr().write_all(line.as_bytes());
    let mut guard = LOG.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(f) = guard.as_mut() {
        let size = f.metadata().map(|m| m.len()).unwrap_or(u64::MAX);
        if size + line.len() as u64 <= MAX_LOG_SIZE {
            let _ = f.write_all(line.as_bytes());
        }
    }
}
