//! Disk guard (gap 2): keeps the sandbox from filling the host volume
//! through the read-write mapping (`rx\`).
//!
//! Two limits, both checked by `start` and then, for the whole session, by a
//! detached guard process (`<host exe> guard ...`, see [`run_cli`]):
//!
//! - **free space**: the volume holding the session must keep at least
//!   `min_free_space` bytes available;
//! - **session bytes**: everything under the session `rx\` folder (files in
//!   sub-folders included) must stay within `max_session_bytes`.
//!
//! On the first violation the guard stops the session (sandbox stopped,
//! session files removed as `stop` does) and records the reason in
//! `<home>\guard-stop.txt`, which the CLI shows afterwards.
//!
//! `rx\` is written by the sandbox, so it is treated as hostile: the scan
//! never follows links or junctions (reparse points are counted, never
//! entered), is bounded in depth and in number of entries (more is itself a
//! violation), counts logical file sizes (a sparse file counts in full, which
//! errs on the safe side) and never deletes anything recursively.
//!
//! Host executables that call [`client::start`](super::client::start) must
//! route the `guard` command to [`run_cli`]: `start` launches the guard as
//! `<current exe> guard ...`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::client::{self, SessionState};
use crate::args::Args;
use crate::win;

/// Default minimum free space on the host volume: 10 GiB.
pub const DEFAULT_MIN_FREE_SPACE: u64 = 10 * 1024 * 1024 * 1024;
/// Default cap on the bytes under the session `rx\` folder: 4 GiB.
pub const DEFAULT_MAX_SESSION_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Margin over the transport files: 16 MiB for the logs, plus one
/// screenshot file of the largest accepted size (in `rx\shots\` until the
/// host has read and removed it).
pub const SESSION_BYTES_MARGIN: u64 =
    16 * 1024 * 1024 + crate::protocol::desktop::MAX_IMAGE_BYTES as u64;
/// Default interval between two checks of the guard process.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(1);
/// Scan bounds: deeper or larger trees count as a violation.
pub const MAX_SCAN_ENTRIES: u64 = 100_000;
pub const MAX_SCAN_DEPTH: usize = 32;

const STOP_FILE: &str = "guard-stop.txt";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuardLimits {
    pub min_free_space: u64,
    pub max_session_bytes: u64,
}

impl Default for GuardLimits {
    fn default() -> Self {
        Self {
            min_free_space: DEFAULT_MIN_FREE_SPACE,
            max_session_bytes: DEFAULT_MAX_SESSION_BYTES,
        }
    }
}

/// Smallest accepted `max_session_bytes` for these transport limits: the
/// transport files can legitimately grow to their limit.
pub fn min_session_bytes(max_file_size: u64, desktop_max_file_size: Option<u64>) -> u64 {
    max_file_size
        .saturating_add(desktop_max_file_size.unwrap_or(0))
        .saturating_add(SESSION_BYTES_MARGIN)
}

/// Human-readable size (binary units).
pub fn fmt_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// Fails if the volume holding `path` has less than `min` bytes available.
pub fn check_free_space(path: &Path, min: u64) -> Result<u64, String> {
    let free = win::free_space(path)
        .map_err(|e| format!("cannot read free space of {}: {e}", path.display()))?;
    if free < min {
        return Err(format!(
            "host free space {} on the volume of {} is below the minimum {} (--min-free-space)",
            fmt_bytes(free),
            path.display(),
            fmt_bytes(min)
        ));
    }
    Ok(free)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// Bytes of every data stream (alternate streams included).
    pub bytes: u64,
    /// Directory entries plus alternate data streams.
    pub entries: u64,
}

/// Total size of the data under `dir`, alternate data streams included,
/// without following reparse points. Errors when the tree exceeds the scan
/// bounds. A missing `dir` counts as empty.
pub fn scan_usage(dir: &Path) -> Result<Usage, String> {
    scan_usage_bounded(dir, MAX_SCAN_ENTRIES, MAX_SCAN_DEPTH)
}

fn scan_usage_bounded(dir: &Path, max_entries: u64, max_depth: usize) -> Result<Usage, String> {
    let mut u = Usage::default();
    let too_many = || format!("{} holds more than {max_entries} entries", dir.display());
    // Streams of one item; falls back to the plain size where the file
    // system cannot list streams.
    // `plain`: size of a file, `None` for a directory (no unnamed stream).
    let add_streams = |u: &mut Usage, path: &Path, plain: Option<u64>| -> Result<(), String> {
        let left = max_entries.saturating_sub(u.entries).min(u32::MAX as u64) as u32;
        // The unnamed stream of a file is already counted as its entry: allow
        // it on top of the budget, so a truncated listing always ends above
        // the bound (an error) instead of exactly at it with streams unseen.
        let budget = if plain.is_some() {
            left.saturating_add(1)
        } else {
            left
        };
        let (bytes, streams) = match win::stream_sizes(path, budget) {
            Ok(v) => v,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            // Only a file system without streams falls back to the plain
            // size; any other failure (access denied, I/O error) would hide
            // what the streams hold, so the measure fails.
            Err(e) if streams_unsupported(&e) => (plain.unwrap_or(0), u32::from(plain.is_some())),
            Err(e) => {
                return Err(format!(
                    "cannot list the data streams of {}: {e}",
                    path.display()
                ));
            }
        };
        u.bytes = u.bytes.saturating_add(bytes.max(plain.unwrap_or(0)));
        // The unnamed stream of a file is the entry itself.
        let extra = if plain.is_some() {
            streams.saturating_sub(1)
        } else {
            streams
        };
        u.entries += u64::from(extra);
        if u.entries > max_entries {
            return Err(too_many());
        }
        Ok(())
    };
    match fs::symlink_metadata(dir) {
        Ok(md) if is_reparse(&md) => {
            return Err(format!("{} is a link or junction", dir.display()));
        }
        Ok(_) => add_streams(&mut u, dir, None)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(u),
        Err(e) => return Err(format!("cannot read {}: {e}", dir.display())),
    }
    let mut stack: Vec<(PathBuf, usize)> = vec![(dir.to_path_buf(), 0)];
    while let Some((d, depth)) = stack.pop() {
        let entries = match fs::read_dir(&d) {
            Ok(e) => e,
            // Deleted by the sandbox during the scan.
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("cannot list {}: {e}", d.display())),
        };
        for entry in entries {
            let entry = entry.map_err(|e| format!("cannot list {}: {e}", d.display()))?;
            u.entries += 1;
            if u.entries > max_entries {
                return Err(too_many());
            }
            let path = entry.path();
            let md = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
            };
            if is_reparse(&md) {
                // Counted as an entry, never entered or measured.
                continue;
            }
            if md.is_dir() {
                if depth + 1 > max_depth {
                    return Err(format!(
                        "{} is nested deeper than {max_depth} levels",
                        dir.display()
                    ));
                }
                add_streams(&mut u, &path, None)?;
                stack.push((path, depth + 1));
            } else {
                add_streams(&mut u, &path, Some(md.len()))?;
            }
        }
    }
    Ok(u)
}

/// Errors of `FindFirstStreamW` meaning the file system cannot list
/// streams at all (not NTFS-like), as opposed to failures on one item.
fn streams_unsupported(e: &io::Error) -> bool {
    const ERROR_INVALID_FUNCTION: i32 = 1;
    const ERROR_NOT_SUPPORTED: i32 = 50;
    const ERROR_INVALID_PARAMETER: i32 = 87;
    matches!(
        e.raw_os_error(),
        Some(ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED | ERROR_INVALID_PARAMETER)
    )
}

fn is_reparse(md: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    md.file_attributes() & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
        != 0
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Ok { free: u64, usage: Usage },
    Violation(String),
}

/// One check of both limits: free space on the volume holding `volume`,
/// bytes under the session folder `rx`.
pub fn check(volume: &Path, rx: &Path, limits: GuardLimits) -> Verdict {
    let free = match check_free_space(volume, limits.min_free_space) {
        Ok(f) => f,
        Err(e) => return Verdict::Violation(e),
    };
    let usage = match scan_usage(rx) {
        Ok(u) => u,
        Err(e) => return Verdict::Violation(format!("session folder check failed: {e}")),
    };
    if usage.bytes > limits.max_session_bytes {
        return Verdict::Violation(format!(
            "the sandbox wrote {} under {} (cap {}, --max-session-bytes)",
            fmt_bytes(usage.bytes),
            rx.display(),
            fmt_bytes(limits.max_session_bytes)
        ));
    }
    Verdict::Ok { free, usage }
}

/// Name of the mutex held by the guard of a session (one guard at most).
fn mutex_name(root: &Path) -> String {
    let leaf: String = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!("Local\\wsb-toolkit-guard-{leaf}")
}

/// Is a guard process running for the session rooted at `root`?
pub fn is_running(root: &Path) -> bool {
    win::mutex_exists(&mutex_name(root))
}

/// Arguments of the guard process for a session.
pub fn guard_args(st: &SessionState, limits: GuardLimits, interval: Duration) -> Vec<String> {
    vec![
        "--root".into(),
        st.root.to_string_lossy().into_owned(),
        "--created".into(),
        st.created.to_string(),
        "--min-free-space".into(),
        limits.min_free_space.to_string(),
        "--max-session-bytes".into(),
        limits.max_session_bytes.to_string(),
        "--interval-ms".into(),
        interval.as_millis().to_string(),
    ]
}

/// Start the guard process of a session. Returns its process id.
pub fn spawn(st: &SessionState, limits: GuardLimits, interval: Duration) -> Result<u32, String> {
    win::spawn_detached_self("guard", &guard_args(st, limits, interval))
        .map_err(|e| format!("cannot start the disk guard: {e}"))
}

fn stop_file(home: &Path) -> PathBuf {
    home.join(STOP_FILE)
}

/// Reason recorded by the guard the last time it stopped a session.
pub fn last_stop(home: &Path) -> Option<String> {
    let t = fs::read_to_string(stop_file(home)).ok()?;
    let t: String = t
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .collect();
    let t = t.trim();
    (!t.is_empty()).then(|| t.replace('\n', "; "))
}

pub fn clear_last_stop(home: &Path) {
    let _ = fs::remove_file(stop_file(home));
}

/// `guard` command: runs until the session ends or a limit is crossed.
pub fn run_cli(a: &mut Args) -> Result<i32, String> {
    let (mut root, mut created) = (None, None);
    let mut limits = GuardLimits::default();
    let mut interval = DEFAULT_INTERVAL;
    while let Some(f) = a.next() {
        match f.as_str() {
            "--root" => root = Some(PathBuf::from(a.value(&f)?)),
            "--created" => created = Some(a.num::<u64>(&f)?),
            "--min-free-space" => limits.min_free_space = a.num(&f)?,
            "--max-session-bytes" => limits.max_session_bytes = a.num(&f)?,
            "--interval-ms" => interval = Duration::from_millis(a.num::<u64>(&f)?.max(50)),
            other => return Err(format!("guard: unknown option {other}")),
        }
    }
    let root = root.ok_or("guard: --root is required")?;
    let created = created.ok_or("guard: --created is required")?;
    let home = super::sandbox::home_dir().map_err(|e| e.to_string())?;
    let Some(_mutex) = win::single_instance(&mutex_name(&root)).map_err(|e| e.to_string())? else {
        return Ok(0); // another guard watches this session
    };
    run(&home, &root, created, limits, interval);
    Ok(0)
}

/// Longest pause between two attempts to stop a session.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Pause before stop attempt `attempt + 1`: grows with the attempts, at
/// least one second, at most [`MAX_RETRY_DELAY`].
fn retry_delay(interval: Duration, attempt: u32) -> Duration {
    interval
        .max(Duration::from_secs(1))
        .saturating_mul(attempt.max(1))
        .min(MAX_RETRY_DELAY)
}

/// What the guard knows about the session it watches.
#[derive(Debug)]
enum Probe<S> {
    /// Still the active session.
    Active(S),
    /// Confirmed stopped or replaced: nothing left to guard.
    Gone,
    /// The state could not be read (for example a sharing violation while
    /// another program holds the file): try again later, never give up on
    /// it.
    Unknown,
}

/// Is the session rooted at `root` and created at `created` still active?
fn probe(home: &Path, root: &Path, created: u64) -> Probe<SessionState> {
    let st = match SessionState::load(home) {
        Ok(Some(st)) if st.root == root && st.created == created => st,
        Ok(_) => return Probe::Gone,
        Err(_) => return Probe::Unknown,
    };
    match root.try_exists() {
        Ok(true) => Probe::Active(st),
        Ok(false) => Probe::Gone,
        Err(_) => Probe::Unknown,
    }
}

/// Stop a session that crossed a limit, retrying until it is stopped or
/// `current` confirms it is no longer the active session (stopped or
/// replaced by someone else). A failed stop leaves the session active (its
/// state is only removed on success), so giving up would leave the sandbox
/// running unguarded. An unreadable state is probed again later; the guard
/// never stops a session it could not confirm is still the same one.
fn enforce_stop<S>(
    mut current: impl FnMut() -> Probe<S>,
    mut stop: impl FnMut(&S) -> Result<Option<PathBuf>, String>,
    mut record: impl FnMut(&str),
    mut pause: impl FnMut(u32),
) {
    let (mut attempt, mut unknown) = (0u32, 0u32);
    loop {
        let s = match current() {
            Probe::Active(s) => s,
            Probe::Gone => return,
            Probe::Unknown => {
                unknown = unknown.saturating_add(1);
                pause(unknown);
                continue;
            }
        };
        unknown = 0;
        attempt = attempt.saturating_add(1);
        match stop(&s) {
            Ok(None) => return,
            Ok(Some(q)) => {
                record(&format!("sandbox files moved to {}", q.display()));
                return;
            }
            Err(e) => {
                record(&format!("stop attempt {attempt} failed, retrying: {e}"));
                pause(attempt);
            }
        }
    }
}

/// Guard loop. Returns when the session is confirmed gone or replaced, or
/// once the guard itself stopped it. An unreadable session state is read
/// again at the next interval: a transient failure never ends the guard.
pub fn run(home: &Path, root: &Path, created: u64, limits: GuardLimits, interval: Duration) {
    loop {
        let st = match probe(home, root, created) {
            Probe::Active(st) => st,
            Probe::Gone => return,
            Probe::Unknown => {
                std::thread::sleep(interval);
                continue;
            }
        };
        if let Verdict::Violation(reason) = check(home, &st.layout().rx_dir(), limits) {
            // Re-read the state: a concurrent `stop` may have ended the
            // session. If it cannot be read, `enforce_stop` probes again.
            if let Probe::Gone = probe(home, root, created) {
                return;
            }
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let mut note = format!(
                "session {} stopped by the disk guard (unix time {now}): {reason}",
                root.display()
            );
            let _ = fs::write(stop_file(home), &note);
            // wsb.exe sessions: stop the sandbox at once. Other modes have no
            // sandbox id: ask the agent to exit (manual mode: power off).
            let graceful = st.mode != client::SessionMode::Wsb;
            enforce_stop(
                || probe(home, root, created),
                |_| {
                    // Serialized with `start` and `stop`; the session is
                    // probed again under the lock, so a session stopped or
                    // replaced meanwhile is never torn down.
                    let Some(_lock) = client::lifecycle_lock(home, Duration::from_secs(60))? else {
                        return Err("another start or stop of this session home is running".into());
                    };
                    match probe(home, root, created) {
                        Probe::Active(cur) => client::stop_session(home, &cur, graceful),
                        Probe::Gone => Ok(None),
                        Probe::Unknown => Err("session state unreadable".into()),
                    }
                },
                |line| {
                    note.push('\n');
                    note.push_str(line);
                    let _ = fs::write(stop_file(home), &note);
                },
                |attempt| std::thread::sleep(retry_delay(interval, attempt)),
            );
            return;
        }
        std::thread::sleep(interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("wsbb-guard-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn scan_counts_nested_files() {
        let d = tmp("nested");
        fs::write(d.join("a.bin"), vec![0u8; 1000]).unwrap();
        fs::create_dir_all(d.join("x").join("y")).unwrap();
        fs::write(d.join("x").join("b.bin"), vec![0u8; 200]).unwrap();
        fs::write(d.join("x").join("y").join("c.bin"), vec![0u8; 30]).unwrap();
        let u = scan_usage(&d).unwrap();
        assert_eq!(u.bytes, 1230);
        assert_eq!(u.entries, 5);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn scan_does_not_follow_junctions() {
        let d = tmp("junction");
        let outside = tmp("junction-target");
        fs::write(outside.join("big.bin"), vec![0u8; 50_000]).unwrap();
        fs::create_dir_all(d.join("rx")).unwrap();
        fs::write(d.join("rx").join("own.bin"), vec![0u8; 10]).unwrap();
        let link = d.join("rx").join("link");
        let ok = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "mklink /J failed");
        let u = scan_usage(&d.join("rx")).unwrap();
        assert_eq!(u.bytes, 10, "the junction target must not be counted");
        assert_eq!(u.entries, 2);
        fs::remove_dir(&link).unwrap(); // removes the junction only
        assert!(outside.join("big.bin").exists());
        let _ = fs::remove_dir_all(&d);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn scan_counts_alternate_data_streams() {
        let d = tmp("ads");
        fs::write(d.join("a.bin"), vec![0u8; 10]).unwrap();
        fs::write(d.join("a.bin:hidden"), vec![0u8; 5000]).unwrap();
        fs::create_dir(d.join("sub")).unwrap();
        fs::write(d.join("sub:hidden"), vec![0u8; 700]).unwrap();
        fs::write(format!("{}:onroot", d.display()), vec![0u8; 3]).unwrap();
        let u = scan_usage(&d).unwrap();
        assert_eq!(u.bytes, 5713, "{u:?}");
        // a.bin, its stream, sub, its stream, the stream of the root.
        assert_eq!(u.entries, 5, "{u:?}");
        assert!(scan_usage_bounded(&d, 4, 8).is_err());
        let _ = fs::remove_dir_all(&d);
    }

    fn probe_of(active: bool) -> Probe<()> {
        if active {
            Probe::Active(())
        } else {
            Probe::Gone
        }
    }

    #[test]
    fn unreadable_state_is_probed_again_never_treated_as_gone() {
        use std::cell::Cell;
        // Two unreadable reads, then the session is active: it is stopped.
        let reads = Cell::new(0);
        let (stops, pauses) = (Cell::new(0), Cell::new(Vec::new()));
        enforce_stop(
            || {
                reads.set(reads.get() + 1);
                match reads.get() {
                    1 | 2 => Probe::Unknown,
                    3 => Probe::Active(()),
                    _ => Probe::Gone,
                }
            },
            |_| {
                stops.set(stops.get() + 1);
                Ok(None)
            },
            |_| {},
            |n| {
                let mut v = pauses.take();
                v.push(n);
                pauses.set(v);
            },
        );
        assert_eq!(stops.get(), 1);
        assert_eq!(pauses.take(), vec![1, 2]);
    }

    #[test]
    fn probe_reads_the_session_state() {
        let home = tmp("probe");
        let root = home.join("sessions").join("s-1");
        fs::create_dir_all(&root).unwrap();
        // No state: gone.
        assert!(matches!(probe(&home, &root, 7), Probe::Gone));
        // Unreadable state (a folder in its place): unknown, not gone.
        fs::create_dir(home.join("session.state")).unwrap();
        assert!(matches!(probe(&home, &root, 7), Probe::Unknown));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn failed_stop_is_retried_until_the_session_ends() {
        use std::cell::Cell;
        // Stop fails twice, then succeeds.
        let (active, calls, pauses) = (Cell::new(true), Cell::new(0), Cell::new(0));
        let mut log = Vec::new();
        enforce_stop(
            || probe_of(active.get()),
            |_| {
                calls.set(calls.get() + 1);
                if calls.get() < 3 {
                    Err("wsb list failed".into())
                } else {
                    active.set(false);
                    Ok(None)
                }
            },
            |l| log.push(l.to_string()),
            |_| pauses.set(pauses.get() + 1),
        );
        assert_eq!((calls.get(), pauses.get()), (3, 2));
        assert_eq!(log.len(), 2);
        assert!(log[1].contains("attempt 2 failed"), "{log:?}");

        // Someone else stops the session between two failed attempts.
        let (active, calls) = (Cell::new(true), Cell::new(0));
        enforce_stop(
            || probe_of(active.get()),
            |_| {
                calls.set(calls.get() + 1);
                Err("still running".into())
            },
            |_| {},
            |_| active.set(false),
        );
        assert_eq!(calls.get(), 1);

        // A session already gone is not stopped at all.
        enforce_stop(
            || Probe::<()>::Gone,
            |_| panic!("must not stop"),
            |_| {},
            |_| {},
        );
    }

    #[test]
    fn retry_delay_grows_and_is_capped() {
        let i = Duration::from_millis(100);
        assert_eq!(retry_delay(i, 1), Duration::from_secs(1));
        assert_eq!(retry_delay(i, 5), Duration::from_secs(5));
        assert_eq!(retry_delay(i, 1000), MAX_RETRY_DELAY);
        assert_eq!(
            retry_delay(Duration::from_secs(2), 3),
            Duration::from_secs(6)
        );
    }

    #[test]
    fn only_unsupported_stream_listing_falls_back() {
        for code in [1, 50, 87] {
            assert!(streams_unsupported(&io::Error::from_raw_os_error(code)));
        }
        // Access denied, sharing violation, I/O device error.
        for code in [5, 32, 1117] {
            assert!(!streams_unsupported(&io::Error::from_raw_os_error(code)));
        }
        assert!(!streams_unsupported(&io::Error::other("x")));
    }

    #[test]
    fn stream_listing_cut_by_the_entry_bound_is_a_violation() {
        // The last file fills the entry budget: its alternate stream must
        // either be measured or make the scan fail, never be skipped.
        let d = tmp("ads-bound");
        fs::write(d.join("f0"), b"x").unwrap();
        fs::write(d.join("f1"), b"x").unwrap();
        fs::write(d.join("f2"), b"x").unwrap();
        fs::write(d.join("f2:big"), vec![0u8; 100_000]).unwrap();
        let err = scan_usage_bounded(&d, 3, 8).unwrap_err();
        assert!(err.contains("more than 3"), "{err}");
        // One more entry of budget: the stream is measured.
        let u = scan_usage_bounded(&d, 4, 8).unwrap();
        assert_eq!(u.bytes, 100_003, "{u:?}");
        assert_eq!(u.entries, 4, "{u:?}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn missing_folder_is_empty_and_link_root_is_refused() {
        let d = tmp("root");
        assert_eq!(scan_usage(&d.join("nope")).unwrap(), Usage::default());
        let target = tmp("root-target");
        let link = d.join("link");
        assert!(
            Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(&link)
                .arg(&target)
                .output()
                .unwrap()
                .status
                .success()
        );
        assert!(scan_usage(&link).unwrap_err().contains("junction"));
        fs::remove_dir(&link).unwrap();
        let _ = fs::remove_dir_all(&d);
        let _ = fs::remove_dir_all(&target);
    }

    #[test]
    fn scan_bounds_are_violations() {
        let d = tmp("bounds");
        for i in 0..5 {
            fs::write(d.join(format!("f{i}")), b"x").unwrap();
        }
        assert!(
            scan_usage_bounded(&d, 4, 8)
                .unwrap_err()
                .contains("more than 4")
        );
        assert_eq!(scan_usage_bounded(&d, 5, 8).unwrap().entries, 5);
        let deep = d.join("a").join("b").join("c");
        fs::create_dir_all(&deep).unwrap();
        assert!(
            scan_usage_bounded(&d, 100, 2)
                .unwrap_err()
                .contains("deeper")
        );
        assert!(scan_usage_bounded(&d, 100, 3).is_ok());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn check_reports_each_limit() {
        let d = tmp("check");
        fs::write(d.join("data.bin"), vec![0u8; 4096]).unwrap();
        let ok = check(
            &d,
            &d,
            GuardLimits {
                min_free_space: 0,
                max_session_bytes: 4096,
            },
        );
        assert!(
            matches!(ok, Verdict::Ok { usage, .. } if usage.bytes == 4096),
            "{ok:?}"
        );
        let cap = check(
            &d,
            &d,
            GuardLimits {
                min_free_space: 0,
                max_session_bytes: 4095,
            },
        );
        assert!(
            matches!(&cap, Verdict::Violation(r) if r.contains("--max-session-bytes")),
            "{cap:?}"
        );
        let free = check(
            &d,
            &d,
            GuardLimits {
                min_free_space: u64::MAX,
                max_session_bytes: u64::MAX,
            },
        );
        assert!(
            matches!(&free, Verdict::Violation(r) if r.contains("--min-free-space")),
            "{free:?}"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn minimum_cap_covers_transport_files() {
        assert_eq!(min_session_bytes(1000, None), 1000 + SESSION_BYTES_MARGIN);
        assert_eq!(
            min_session_bytes(1000, Some(5000)),
            6000 + SESSION_BYTES_MARGIN
        );
        assert!(DEFAULT_MAX_SESSION_BYTES >= min_session_bytes(256 << 20, Some(1 << 30)));
        // A screenshot file of the largest size fits in the margin.
        assert!(
            SESSION_BYTES_MARGIN >= crate::protocol::desktop::MAX_IMAGE_BYTES as u64 + (16 << 20)
        );
    }

    #[test]
    fn sizes_are_readable() {
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(10 * 1024 * 1024 * 1024), "10.0 GiB");
    }
}
