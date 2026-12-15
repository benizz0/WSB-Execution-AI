//! Host side: session state, channel to the agent and the CLI commands
//! (`start`, `status`, `exec`, `put`, `get`, `stop`).

use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, DETACHED_PROCESS,
};

use super::guard::{self, GuardLimits};
use super::retrieve::{self, GetLimits};
use super::sandbox::{
    self, GUEST_AGENT_EXE, GUEST_OUT_DIR, GUEST_RX_DIR, GUEST_STAGING_DIR, GUEST_TX_DIR,
    ReadOnlyMap, RxWriter, SandboxOptions, SessionLayout,
};
use super::staging::{self, PutLimits, Staged};
use crate::protocol::{
    DEFAULT_MAX_PAYLOAD, ErrorCode, ErrorPayload, ExecRequest, ExitReason, ExitStatus, Frame,
    FrameReader, HEADER_LEN, Hello, MAX_SUPPORTED_VERSION, MIN_SUPPORTED_VERSION, MessageType,
    ReadError, Rotate, SESSION_STREAM, write_frame,
};
use crate::transport::file_stream::{create_segment_file, segment_path};
use crate::transport::{
    DEFAULT_MAX_FILE_SIZE, FileReader, FileWriter, G2H_FORMAT, H2G_FORMAT, PollConfig,
    TransportError, create_transport_file,
};
use crate::win::{self, FileIdentity};

pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
/// No frame at all from the agent on our stream for this long => agent lost.
pub const PEER_SILENCE_LIMIT: Duration = Duration::from_secs(20);
/// Extra time granted to the agent to report a remote timeout.
const TIMEOUT_GRACE: Duration = Duration::from_secs(15);

// CLI exit codes used by the bridge itself.
pub const EXIT_BRIDGE_ERROR: i32 = 125;
pub const EXIT_TIMEOUT: i32 = 124;
pub const EXIT_SPAWN_FAILED: i32 = 127;
pub const EXIT_CANCELLED: i32 = 130;

/// Default size limit of the desktop transport files (screenshots are large;
/// the host-to-guest file is sparse, the guest-to-host one grows with use).
pub const DEFAULT_DESKTOP_MAX_FILE_SIZE: u64 = 1024 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionMode {
    /// Sandbox started headless with `wsb start`, agent started with `wsb exec`.
    Wsb,
    /// `.wsb` file opened with WindowsSandbox.exe, agent started by LogonCommand.
    Manual,
    /// Agent running on the host itself. Testing only: commands run on the HOST.
    Local,
}

impl SessionMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Wsb => "wsb",
            Self::Manual => "manual",
            Self::Local => "local",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "wsb" => Some(Self::Wsb),
            "manual" => Some(Self::Manual),
            "local" => Some(Self::Local),
            _ => None,
        }
    }

    pub fn is_sandbox(self) -> bool {
        self != Self::Local
    }
}

// ---------------------------------------------------------------------------
// Session state (host-only file, never exposed to the sandbox)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct SessionState {
    pub mode: SessionMode,
    pub sandbox_id: String,
    pub root: PathBuf,
    pub tx_id: FileIdentity,
    pub rx_id: FileIdentity,
    pub max_file_size: u64,
    pub max_payload: u32,
    pub agent_pid: u32,
    pub agent_info: String,
    pub created: u64,
    pub sandbox: SandboxOptions,
    /// Desktop agent channel (`start --desktop`).
    pub desktop: Option<DesktopState>,
    /// Disk guard of the session (absent in states written by older builds).
    pub guard: Option<GuardState>,
}

#[derive(Debug, Clone, Copy)]
pub struct GuardState {
    pub pid: u32,
    pub limits: GuardLimits,
}

#[derive(Debug, Clone)]
pub struct DesktopState {
    pub tx_id: FileIdentity,
    pub rx_id: FileIdentity,
    pub max_file_size: u64,
    /// Width of the logical screen space.
    pub width: u32,
    pub agent_pid: u32,
    pub agent_info: String,
}

fn state_path(home: &Path) -> PathBuf {
    home.join("session.state")
}

fn fmt_id(i: FileIdentity) -> String {
    format!("{:08x}:{:016x}", i.volume_serial, i.file_index)
}

fn parse_id(s: &str) -> Option<FileIdentity> {
    let (a, b) = s.split_once(':')?;
    Some(FileIdentity {
        volume_serial: u32::from_str_radix(a, 16).ok()?,
        file_index: u64::from_str_radix(b, 16).ok()?,
    })
}

impl SessionState {
    pub fn layout(&self) -> SessionLayout {
        SessionLayout::new(self.root.clone())
    }

    pub fn save(&self, home: &Path) -> io::Result<()> {
        let clean = |s: &str| -> String { s.chars().filter(|c| !c.is_control()).collect() };
        let info = clean(&self.agent_info);
        let mut text = format!(
            "mode={}\nsandbox_id={}\nroot={}\ntx_id={}\nrx_id={}\nmax_file_size={}\nmax_payload={}\nagent_pid={}\nagent_info={}\ncreated={}\nnetwork={}\n",
            self.mode.as_str(),
            self.sandbox_id,
            self.root.display(),
            fmt_id(self.tx_id),
            fmt_id(self.rx_id),
            self.max_file_size,
            self.max_payload,
            self.agent_pid,
            info,
            self.created,
            u8::from(self.sandbox.network)
        );
        // Windows paths cannot contain '|' or line breaks.
        for m in &self.sandbox.read_only {
            text.push_str(&format!("map_ro={}|{}\n", m.host.display(), m.guest));
        }
        if let Some(d) = &self.desktop {
            text.push_str(&format!(
                "desktop_tx_id={}\ndesktop_rx_id={}\ndesktop_max_file_size={}\ndesktop_width={}\ndesktop_pid={}\ndesktop_info={}\n",
                fmt_id(d.tx_id),
                fmt_id(d.rx_id),
                d.max_file_size,
                d.width,
                d.agent_pid,
                clean(&d.agent_info)
            ));
        }
        if let Some(g) = &self.guard {
            text.push_str(&format!(
                "guard_pid={}\nmin_free_space={}\nmax_session_bytes={}\n",
                g.pid, g.limits.min_free_space, g.limits.max_session_bytes
            ));
        }
        let tmp = home.join("session.state.tmp");
        fs::write(&tmp, text)?;
        fs::rename(tmp, state_path(home))
    }

    pub fn load(home: &Path) -> Result<Option<Self>, String> {
        let text = match fs::read_to_string(state_path(home)) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("cannot read session state: {e}")),
        };
        let get = |k: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(k).and_then(|r| r.strip_prefix('=')))
                .map(str::to_owned)
                .ok_or_else(|| format!("session state: missing {k}"))
        };
        let bad = |k: &str| format!("session state: invalid {k}");
        Ok(Some(Self {
            mode: SessionMode::parse(&get("mode")?).ok_or_else(|| bad("mode"))?,
            sandbox_id: get("sandbox_id")?,
            root: PathBuf::from(get("root")?),
            tx_id: parse_id(&get("tx_id")?).ok_or_else(|| bad("tx_id"))?,
            rx_id: parse_id(&get("rx_id")?).ok_or_else(|| bad("rx_id"))?,
            max_file_size: get("max_file_size")?
                .parse()
                .map_err(|_| bad("max_file_size"))?,
            max_payload: get("max_payload")?
                .parse()
                .map_err(|_| bad("max_payload"))?,
            agent_pid: get("agent_pid")?.parse().map_err(|_| bad("agent_pid"))?,
            agent_info: get("agent_info")?,
            created: get("created")?.parse().map_err(|_| bad("created"))?,
            sandbox: SandboxOptions {
                network: get("network").is_ok_and(|v| v == "1"),
                read_only: text
                    .lines()
                    .filter_map(|l| l.strip_prefix("map_ro="))
                    .map(|v| {
                        let (h, g) = v.split_once('|').ok_or_else(|| bad("map_ro"))?;
                        Ok(ReadOnlyMap {
                            host: PathBuf::from(h),
                            guest: g.to_string(),
                        })
                    })
                    .collect::<Result<_, String>>()?,
            },
            desktop: match get("desktop_tx_id") {
                Err(_) => None,
                Ok(tx) => Some(DesktopState {
                    tx_id: parse_id(&tx).ok_or_else(|| bad("desktop_tx_id"))?,
                    rx_id: parse_id(&get("desktop_rx_id")?).ok_or_else(|| bad("desktop_rx_id"))?,
                    max_file_size: get("desktop_max_file_size")?
                        .parse()
                        .map_err(|_| bad("desktop_max_file_size"))?,
                    width: get("desktop_width")?
                        .parse()
                        .map_err(|_| bad("desktop_width"))?,
                    agent_pid: get("desktop_pid")?
                        .parse()
                        .map_err(|_| bad("desktop_pid"))?,
                    agent_info: get("desktop_info")?,
                }),
            },
            guard: match get("guard_pid") {
                Err(_) => None,
                Ok(pid) => Some(GuardState {
                    pid: pid.parse().map_err(|_| bad("guard_pid"))?,
                    limits: GuardLimits {
                        min_free_space: get("min_free_space")?
                            .parse()
                            .map_err(|_| bad("min_free_space"))?,
                        max_session_bytes: get("max_session_bytes")?
                            .parse()
                            .map_err(|_| bad("max_session_bytes"))?,
                    },
                }),
            },
        }))
    }

    /// Remove the state file, but only while it still describes this
    /// session (same root and creation time): a stop that finishes late must
    /// never delete the state of a session started after it.
    fn remove_if_current(home: &Path, st: &SessionState) -> bool {
        match Self::load(home) {
            Ok(Some(cur)) if cur.root == st.root && cur.created == st.created => {
                let _ = fs::remove_file(state_path(home));
                true
            }
            _ => false,
        }
    }
}

// ---------------------------------------------------------------------------
// Session lifecycle lock
// ---------------------------------------------------------------------------

/// How long `start` and `stop` wait for another lifecycle operation.
const LIFECYCLE_WAIT: Duration = Duration::from_secs(15 * 60);

fn lifecycle_mutex_name(home: &Path) -> String {
    // FNV-1a of the lower-case home path: one lock per bridge home.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in home.to_string_lossy().to_lowercase().bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("Local\\wsb-toolkit-lifecycle-{h:016x}")
}

/// Cross-process lock of the session lifecycle of one bridge home. `start`,
/// `stop` and each stop attempt of the disk guard hold it, so two of them
/// never create or tear down sessions of the same home at once. `None` on
/// timeout.
pub(crate) fn lifecycle_lock(
    home: &Path,
    wait: Duration,
) -> Result<Option<win::HeldMutex>, String> {
    win::lock_mutex(&lifecycle_mutex_name(home), wait)
        .map_err(|e| format!("cannot lock the session lifecycle: {e}"))
}

/// Lifecycle lock for a CLI command: says so when it has to wait.
fn wait_lifecycle(home: &Path) -> Result<win::HeldMutex, String> {
    if let Some(l) = lifecycle_lock(home, Duration::ZERO)? {
        return Ok(l);
    }
    eprintln!("wsb-bridge: waiting for another start or stop of this session home to finish");
    lifecycle_lock(home, LIFECYCLE_WAIT)?.ok_or_else(|| {
        "another start or stop of this session home is still running; try again later".into()
    })
}

// ---------------------------------------------------------------------------
// Host channel
// ---------------------------------------------------------------------------

/// Which agent a channel talks to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelKind {
    /// Process execution agent (SYSTEM): `tx\stream.bin`, `rx\stream.bin`.
    Exec,
    /// Desktop agent (user session): `tx\desktop.bin`, `rx\desktop.bin`.
    Desktop,
}

/// Files of a channel. `tx`, `rx` and the identities are those of segment 0;
/// the files of segment n are derived with [`segment_path`] and their
/// identities are kept in the lock file.
#[derive(Clone)]
struct ChannelFiles {
    tx: PathBuf,
    rx: PathBuf,
    lock: PathBuf,
    tx_id: FileIdentity,
    rx_id: FileIdentity,
    max_file_size: u64,
}

fn channel_files(state: &SessionState, kind: ChannelKind) -> Result<ChannelFiles, String> {
    let l = state.layout();
    Ok(match kind {
        ChannelKind::Exec => ChannelFiles {
            tx: l.tx_file(),
            rx: l.rx_file(),
            lock: l.lock_file(),
            tx_id: state.tx_id,
            rx_id: state.rx_id,
            max_file_size: state.max_file_size,
        },
        ChannelKind::Desktop => {
            let d = state
                .desktop
                .as_ref()
                .ok_or("this session has no desktop agent (use `start --desktop`)")?;
            ChannelFiles {
                tx: l.desktop_tx_file(),
                rx: l.desktop_rx_file(),
                lock: l.desktop_lock_file(),
                tx_id: d.tx_id,
                rx_id: d.rx_id,
                max_file_size: d.max_file_size,
            }
        }
    })
}

/// Connection of one CLI process to the agent. Several CLI processes may be
/// connected at the same time: writes to the host-to-guest file are
/// serialized with a lock on `host.lock`, and each process filters the
/// guest-to-host file by stream id.
///
/// The transport moves from one pair of files ("segment") to the next
/// before a file fills up (issue #6): a host writer starts the next
/// segment when the host-to-guest file is half full, a reader when the
/// agent asks for it (`RotateRequest`). Starting a segment creates its
/// files, records it in `host.lock` and ends the current host-to-guest file
/// with `Rotate(n)`; every writer then writes to the new file. The agent
/// switches when it reads `Rotate(n)` and ends its guest-to-host file with
/// the same frame, which readers follow (see [`SegmentFrames`]).
pub struct HostChannel {
    pub state: SessionState,
    files: ChannelFiles,
    writer: FileWriter,
    /// Segment of `writer`.
    write_segment: u64,
    lock: Arc<File>,
    /// Warned that the next segment could not be started.
    rotation_warned: bool,
    /// Guest-to-host frames, across segments.
    pub frames: SegmentFrames,
}

// host.lock layout, u64 LE fields:
//   0  next stream id
//   8  rx checkpoint: offset in the guest-to-host file of segment [16]
//  16  segment of the rx checkpoint
//  24  current segment: the one host writers append to
//  32  lowest segment whose files may still exist
//  64  READER_SLOTS reader slots: process id (0: free), segment it reads.
//      Files of a segment are deleted only once every reader is past it.
//  LOCK_TABLE  identities of segment n >= 1 (segment 0: in the session
//      state) at LOCK_TABLE + 40 * (n - 1): segment, tx volume serial,
//      tx file index, rx volume serial, rx file index
// A lock file written by an older build (16 bytes) reads as segment 0.
const LOCK_COUNTER: u64 = 0;
const LOCK_CHECKPOINT: u64 = 8;
const LOCK_CHECKPOINT_SEGMENT: u64 = 16;
const LOCK_SEGMENT: u64 = 24;
const LOCK_RETIRED: u64 = 32;
const LOCK_READERS: u64 = 64;
const READER_SLOTS: u64 = 64;
const LOCK_TABLE: u64 = LOCK_READERS + 16 * READER_SLOTS;
const SEGMENT_ENTRY: u64 = 40;
/// Room kept at the end of a host-to-guest file for the `Rotate` frame.
const ROTATE_RESERVE: u64 = 4096;

fn segment_entry(segment: u64) -> Result<u64, String> {
    (segment - 1)
        .checked_mul(SEGMENT_ENTRY)
        .and_then(|o| o.checked_add(LOCK_TABLE))
        .ok_or_else(|| format!("transport segment {segment} out of range"))
}

/// Is the process of a reader slot still running?
fn reader_alive(pid: u64) -> bool {
    pid == u64::from(std::process::id()) || !win::wait_pid_exit(pid as u32, Duration::ZERO)
}

/// Take a free reader slot (or one of a process that is gone).
fn claim_reader_slot(g: &mut LockGuard<'_>, segment: u64) -> Result<Option<u64>, String> {
    let me = u64::from(std::process::id());
    for i in 0..READER_SLOTS {
        let at = LOCK_READERS + 16 * i;
        let pid = g.read_u64(at)?;
        if pid == 0 || (pid != me && !reader_alive(pid)) {
            g.write_u64(at + 8, segment)?;
            g.write_u64(at, me)?;
            return Ok(Some(i));
        }
    }
    Ok(None)
}

/// Lowest segment a running reader is in (`u64::MAX`: none).
fn lowest_reader(g: &mut LockGuard<'_>) -> Result<u64, String> {
    let mut low = u64::MAX;
    for i in 0..READER_SLOTS {
        let at = LOCK_READERS + 16 * i;
        let pid = g.read_u64(at)?;
        if pid != 0 && reader_alive(pid) {
            low = low.min(g.read_u64(at + 8)?);
        }
    }
    Ok(low)
}

fn segment_ids(
    g: &mut LockGuard<'_>,
    files: &ChannelFiles,
    segment: u64,
) -> Result<(FileIdentity, FileIdentity), String> {
    if segment == 0 {
        return Ok((files.tx_id, files.rx_id));
    }
    let at = segment_entry(segment)?;
    if g.read_u64(at)? != segment {
        return Err(format!("transport segment {segment} is unknown"));
    }
    let id = |vol: u64, index: u64| FileIdentity {
        volume_serial: vol as u32,
        file_index: index,
    };
    Ok((
        id(g.read_u64(at + 8)?, g.read_u64(at + 16)?),
        id(g.read_u64(at + 24)?, g.read_u64(at + 32)?),
    ))
}

fn record_segment(
    g: &mut LockGuard<'_>,
    segment: u64,
    tx: FileIdentity,
    rx: FileIdentity,
) -> Result<(), String> {
    let at = segment_entry(segment)?;
    g.write_u64(at + 8, u64::from(tx.volume_serial))?;
    g.write_u64(at + 16, tx.file_index)?;
    g.write_u64(at + 24, u64::from(rx.volume_serial))?;
    g.write_u64(at + 32, rx.file_index)?;
    g.write_u64(at, segment)
}

/// Create a file of a new segment, replacing one an interrupted rotation
/// may have left.
fn create_fresh(
    path: &Path,
    format: crate::transport::Format,
    capacity: u64,
    segment: u64,
) -> Result<FileIdentity, String> {
    match create_segment_file(path, format, capacity, segment) {
        Err(TransportError::Io(e)) if e.kind() == io::ErrorKind::AlreadyExists => {
            fs::remove_file(path).map_err(|e| format!("remove {}: {e}", path.display()))?;
            create_segment_file(path, format, capacity, segment)
        }
        r => r,
    }
    .map_err(|e| format!("create {}: {e}", path.display()))
}

/// Start the next segment, `host.lock` held: create its files, record
/// them, then end the current host-to-guest file with `Rotate`. Returns the
/// new segment.
fn rotate_locked(
    g: &mut LockGuard<'_>,
    files: &ChannelFiles,
    max_payload: u32,
) -> Result<u64, String> {
    let cur = g.read_u64(LOCK_SEGMENT)?;
    let next = cur
        .checked_add(1)
        .ok_or("transport segment numbers exhausted")?;
    let (cur_tx_id, _) = segment_ids(g, files, cur)?;
    let mut old = FileWriter::open(
        &segment_path(&files.tx, cur),
        H2G_FORMAT,
        files.max_file_size,
        false,
        true,
        Some(cur_tx_id),
    )
    .map_err(|e| format!("open host-to-guest file: {e}"))?;
    let tx = segment_path(&files.tx, next);
    let rx = segment_path(&files.rx, next);
    let discard = || {
        let _ = fs::remove_file(&tx);
        let _ = fs::remove_file(&rx);
    };
    let created = create_fresh(&tx, H2G_FORMAT, files.max_file_size, next).and_then(|tx_id| {
        create_fresh(&rx, G2H_FORMAT, files.max_file_size, next).map(|rx_id| (tx_id, rx_id))
    });
    let (tx_id, rx_id) = created.inspect_err(|_| discard())?;
    record_segment(g, next, tx_id, rx_id)?;
    g.write_u64(LOCK_SEGMENT, next)?;
    let frame = Frame::new(
        MessageType::Rotate,
        SESSION_STREAM,
        Rotate { segment: next }.encode(),
    );
    if let Err(e) = write_frame(&mut old, &frame, max_payload) {
        let _ = g.write_u64(LOCK_SEGMENT, cur);
        discard();
        return Err(format!("cannot announce transport segment {next}: {e}"));
    }
    Ok(next)
}

/// Open the lock file of a channel.
fn open_lock(files: &ChannelFiles) -> Result<File, String> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(&files.lock)
        .map_err(|e| format!("open {}: {e}", files.lock.display()))
}

impl HostChannel {
    pub fn open(state: SessionState, poll: PollConfig) -> Result<Self, String> {
        Self::open_kind(state, ChannelKind::Exec, poll)
    }

    pub fn open_kind(
        state: SessionState,
        kind: ChannelKind,
        poll: PollConfig,
    ) -> Result<Self, String> {
        let files = channel_files(&state, kind)?;
        let lock = Arc::new(open_lock(&files)?);
        let mut g = LockGuard::new(&lock)?;
        // Our requests go to the current segment, so do the answers.
        let segment = g.read_u64(LOCK_SEGMENT)?;
        let (tx_id, _) = segment_ids(&mut g, &files, segment)?;
        let writer = FileWriter::open(
            &segment_path(&files.tx, segment),
            H2G_FORMAT,
            files.max_file_size,
            false,
            true, // several CLI processes append, serialized by the lock file
            Some(tx_id),
        )
        .map_err(|e| format!("open host-to-guest file: {e}"))?;
        // Read from the checkpoint even when it is in an older segment
        // whose files still exist: reading on from there follows the
        // agent's Rotate frames, and following one is what deletes the
        // segments the agent has left. A client that got all its answers
        // before the agent's Rotate frame stops without following it.
        let checkpoint = g.read_u64(LOCK_CHECKPOINT_SEGMENT)?;
        let older = checkpoint < segment && checkpoint >= g.read_u64(LOCK_RETIRED)?;
        let open_rx = |g: &mut LockGuard<'_>, seg: u64| -> Result<FileReader, String> {
            let (_, rx_id) = segment_ids(g, &files, seg)?;
            FileReader::open(
                &segment_path(&files.rx, seg),
                G2H_FORMAT,
                poll,
                files.max_file_size,
                false,
                Some(rx_id),
            )
            .map_err(|e| format!("open guest-to-host file: {e}"))
        };
        let (read_segment, mut reader) =
            match older.then(|| open_rx(&mut g, checkpoint).ok()).flatten() {
                Some(r) => (checkpoint, r),
                None => (segment, open_rx(&mut g, segment)?),
            };
        if checkpoint == read_segment {
            reader.set_offset(g.read_u64(LOCK_CHECKPOINT)?);
        }
        let slot = claim_reader_slot(&mut g, read_segment)?;
        drop(g);
        if slot.is_none() {
            eprintln!(
                "wsb-bridge: WARNING: more than {READER_SLOTS} clients of this session; this one may fail when the transport moves to a new segment"
            );
        }
        let frames = SegmentFrames {
            frames: FrameReader::new(reader, state.max_payload),
            segment: read_segment,
            files: files.clone(),
            lock: lock.clone(),
            poll,
            max_payload: state.max_payload,
            slot,
        };
        Ok(Self {
            state,
            files,
            writer,
            write_segment: segment,
            lock,
            rotation_warned: false,
            frames,
        })
    }

    /// Point `writer` at the current segment.
    fn sync_writer(&mut self, g: &mut LockGuard<'_>) -> Result<(), String> {
        let cur = g.read_u64(LOCK_SEGMENT)?;
        if cur != self.write_segment {
            let (tx_id, _) = segment_ids(g, &self.files, cur)?;
            self.writer = FileWriter::open(
                &segment_path(&self.files.tx, cur),
                H2G_FORMAT,
                self.files.max_file_size,
                false,
                true,
                Some(tx_id),
            )
            .map_err(|e| format!("open host-to-guest file: {e}"))?;
            self.write_segment = cur;
        }
        Ok(())
    }

    pub fn send(&mut self, frame: &Frame) -> Result<(), String> {
        let lock = self.lock.clone();
        let mut g = LockGuard::new(&lock)?;
        self.sync_writer(&mut g)?;
        let cap = self.files.max_file_size;
        let len = (HEADER_LEN + frame.payload.len()) as u64;
        let used = self.writer.refresh().map_err(|e| e.to_string())?;
        let fits = used + len + ROTATE_RESERVE <= cap;
        if !fits || used >= cap / 2 {
            match rotate_locked(&mut g, &self.files, self.state.max_payload) {
                Ok(_) => self.sync_writer(&mut g)?,
                // Still room for this frame: the next one tries again.
                Err(e) if fits => {
                    if !self.rotation_warned {
                        self.rotation_warned = true;
                        eprintln!("wsb-bridge: cannot start the next transport segment: {e}");
                    }
                }
                Err(e) => return Err(e),
            }
        }
        write_frame(&mut self.writer, frame, self.state.max_payload).map_err(|e| e.to_string())
    }

    pub fn alloc_stream(&mut self) -> Result<u32, String> {
        let mut g = LockGuard::new(&self.lock)?;
        let mut id = g.read_u64(LOCK_COUNTER)? as u32;
        if id == 0 {
            id = 1;
        }
        let next = id.checked_add(1).ok_or("stream ids exhausted")?;
        g.write_u64(LOCK_COUNTER, next as u64)?;
        Ok(id)
    }

    /// Remember a frame boundary so that later CLI processes do not rescan
    /// the whole guest-to-host file.
    pub fn save_checkpoint(&mut self) {
        self.frames.save_checkpoint();
    }
}

/// Guest-to-host frames of a channel, across segments: follows the agent's
/// `Rotate` frames to the next file and serves its `RotateRequest`s. Every
/// other frame is returned.
pub struct SegmentFrames {
    frames: FrameReader,
    /// Segment being read.
    segment: u64,
    files: ChannelFiles,
    lock: Arc<File>,
    poll: PollConfig,
    max_payload: u32,
    /// Reader slot in `host.lock`: keeps the files of our segment.
    slot: Option<u64>,
}

impl Drop for SegmentFrames {
    fn drop(&mut self) {
        if let Some(i) = self.slot
            && let Ok(mut g) = LockGuard::new(&self.lock)
        {
            let _ = g.write_u64(LOCK_READERS + 16 * i, 0);
        }
    }
}

impl SegmentFrames {
    /// Read the next frame (see [`FrameReader::read_frame`]). A rotation the
    /// host did not start, out of order, or not at the end of its file is a
    /// transport error.
    pub fn read_frame(
        &mut self,
        deadline: Option<Instant>,
        cancel: Option<&AtomicBool>,
    ) -> Result<Frame, ReadError> {
        loop {
            let f = self.frames.read_frame(deadline, cancel)?;
            if f.stream_id != SESSION_STREAM {
                return Ok(f);
            }
            match f.msg_type {
                MessageType::Rotate => self
                    .follow(&f.payload)
                    .map_err(|e| ReadError::Transport(TransportError::Disconnected(e)))?,
                MessageType::RotateRequest => self.serve_request(&f.payload),
                _ => return Ok(f),
            }
        }
    }

    /// Segment being read.
    pub fn segment(&self) -> u64 {
        self.segment
    }

    /// File offset of the start of the next frame in the current segment.
    pub fn boundary_offset(&self) -> Option<u64> {
        self.frames.boundary_offset()
    }

    /// The agent ended its guest-to-host file with `Rotate(n)`: go on in the
    /// file of segment n. The agent has left the previous segment: its files
    /// (and older ones) are deleted once no other reader is in them.
    fn follow(&mut self, payload: &[u8]) -> Result<(), String> {
        let seg = Rotate::decode(payload)
            .map_err(|e| format!("invalid rotation from the agent: {e}"))?
            .segment;
        if Some(seg) != self.segment.checked_add(1) {
            return Err(format!(
                "unexpected rotation to segment {seg} at the end of segment {}",
                self.segment
            ));
        }
        let boundary = self.frames.boundary_offset();
        if boundary != Some(self.frames.transport().offset()) {
            return Err("data after the rotation frame".into());
        }
        let lock = self.lock.clone();
        let mut g = LockGuard::new(&lock)?;
        if seg > g.read_u64(LOCK_SEGMENT)? {
            return Err(format!(
                "rotation to segment {seg}, which the host did not start"
            ));
        }
        let (_, rx_id) = segment_ids(&mut g, &self.files, seg)?;
        let reader = FileReader::open(
            &segment_path(&self.files.rx, seg),
            G2H_FORMAT,
            self.poll,
            self.files.max_file_size,
            false,
            Some(rx_id),
        )
        .map_err(|e| format!("open guest-to-host file of segment {seg}: {e}"))?;
        self.frames = FrameReader::new(reader, self.max_payload);
        let left = self.segment;
        self.segment = seg;
        if let Some(i) = self.slot {
            g.write_u64(LOCK_READERS + 16 * i + 8, seg)?;
        }
        if g.read_u64(LOCK_CHECKPOINT_SEGMENT)? < seg {
            g.write_u64(LOCK_CHECKPOINT, 0)?;
            g.write_u64(LOCK_CHECKPOINT_SEGMENT, seg)?;
        }
        let keep = lowest_reader(&mut g)?.min(left + 1);
        let retired = g.read_u64(LOCK_RETIRED)?;
        if retired < keep {
            for k in retired..keep {
                let _ = fs::remove_file(segment_path(&self.files.tx, k));
                let _ = fs::remove_file(segment_path(&self.files.rx, k));
            }
            g.write_u64(LOCK_RETIRED, keep)?;
        }
        Ok(())
    }

    /// The agent asks for segment n: start it, unless that was done already
    /// (every reader sees the request). Only a request from the current
    /// segment, past a quarter of its file, is served: the guest cannot make
    /// the host create files at will.
    fn serve_request(&mut self, payload: &[u8]) {
        let Ok(req) = Rotate::decode(payload) else {
            return;
        };
        if self.frames.transport().offset() < self.files.max_file_size / 4 {
            return;
        }
        let lock = self.lock.clone();
        let Ok(mut g) = LockGuard::new(&lock) else {
            return;
        };
        match g.read_u64(LOCK_SEGMENT) {
            Ok(cur) if cur == self.segment && cur.checked_add(1) == Some(req.segment) => {}
            _ => return,
        }
        if let Err(e) = rotate_locked(&mut g, &self.files, self.max_payload) {
            eprintln!(
                "wsb-bridge: cannot start transport segment {}: {e}",
                req.segment
            );
        }
    }

    fn save_checkpoint(&mut self) {
        let Some(off) = self.frames.boundary_offset() else {
            return;
        };
        let lock = self.lock.clone();
        let Ok(mut g) = LockGuard::new(&lock) else {
            return;
        };
        let (Ok(seg), Ok(cur)) = (
            g.read_u64(LOCK_CHECKPOINT_SEGMENT),
            g.read_u64(LOCK_CHECKPOINT),
        ) else {
            return;
        };
        if (self.segment, off) > (seg, cur) {
            let _ = g.write_u64(LOCK_CHECKPOINT, off);
            let _ = g.write_u64(LOCK_CHECKPOINT_SEGMENT, self.segment);
        }
    }
}

struct LockGuard<'a>(&'a File);

impl<'a> LockGuard<'a> {
    fn new(f: &'a File) -> Result<Self, String> {
        f.lock().map_err(|e| format!("lock host.lock: {e}"))?;
        Ok(Self(f))
    }
    fn read_u64(&mut self, off: u64) -> Result<u64, String> {
        let mut b = [0u8; 8];
        let n = self.0.seek_read(&mut b, off).map_err(|e| e.to_string())?;
        if n < 8 {
            return Ok(0);
        }
        Ok(u64::from_le_bytes(b))
    }
    fn write_u64(&mut self, off: u64, v: u64) -> Result<(), String> {
        self.0
            .seek_write(&v.to_le_bytes(), off)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

impl Drop for LockGuard<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

// ---------------------------------------------------------------------------
// Stream execution
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum StreamError {
    /// Local deadline expired without an Exit from the agent.
    Timeout,
    /// Ctrl-C: the remote process was asked to stop.
    Cancelled,
    AgentLost(String),
    Bridge(String),
}

impl std::fmt::Display for StreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => write!(f, "timed out waiting for the remote process"),
            Self::Cancelled => write!(f, "cancelled"),
            Self::AgentLost(w) => write!(f, "agent not responding: {w}"),
            Self::Bridge(w) => write!(f, "bridge error: {w}"),
        }
    }
}

pub struct StreamOptions<'a> {
    pub request: ExecRequest,
    /// Chunks to send to the remote stdin; `None` closes stdin immediately.
    pub stdin: Option<mpsc::Receiver<Option<Vec<u8>>>>,
    pub cancel: Option<&'a AtomicBool>,
}

/// Run one remote process and forward its output to `on_output`.
pub fn run_stream(
    ch: &mut HostChannel,
    opts: StreamOptions<'_>,
    on_output: &mut dyn FnMut(MessageType, &[u8]),
) -> Result<ExitStatus, StreamError> {
    let sid = ch.alloc_stream().map_err(StreamError::Bridge)?;
    let timeout_ms = opts.request.timeout_ms;
    ch.send(&Frame::new(MessageType::Exec, sid, opts.request.encode()))
        .map_err(StreamError::Bridge)?;
    // Immediate heartbeat: its echo proves the agent is alive.
    ch.send(&Frame::empty(MessageType::Heartbeat, sid))
        .map_err(StreamError::Bridge)?;
    let mut stdin = opts.stdin;
    if stdin.is_none() {
        ch.send(&Frame::empty(MessageType::StdinEof, sid))
            .map_err(StreamError::Bridge)?;
    }

    let start = Instant::now();
    let local_deadline =
        (timeout_ms > 0).then(|| start + Duration::from_millis(timeout_ms as u64) + TIMEOUT_GRACE);
    let mut last_peer = start;
    let mut next_hb = start + HEARTBEAT_INTERVAL;
    let mut kill_sent: Option<Instant> = None;
    let mut cancelled = false;

    let result = loop {
        let now = Instant::now();
        if !cancelled && opts.cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
            cancelled = true;
        }
        let must_kill = cancelled || local_deadline.is_some_and(|d| now >= d);
        if must_kill && kill_sent.is_none() {
            let _ = ch.send(&Frame::empty(MessageType::Kill, sid));
            kill_sent = Some(now);
        }
        if let Some(t) = kill_sent
            && now.duration_since(t) > Duration::from_secs(5)
        {
            break Err(if cancelled {
                StreamError::Cancelled
            } else {
                StreamError::Timeout
            });
        }
        if let Some(rx) = &stdin {
            loop {
                match rx.try_recv() {
                    Ok(Some(chunk)) => {
                        if let Err(e) = ch.send(&Frame::new(MessageType::Stdin, sid, chunk)) {
                            eprintln!("wsb-bridge: cannot forward stdin: {e}");
                            break;
                        }
                    }
                    Ok(None) | Err(mpsc::TryRecvError::Disconnected) => {
                        let _ = ch.send(&Frame::empty(MessageType::StdinEof, sid));
                        stdin = None;
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                }
            }
        }
        if now >= next_hb {
            if let Err(e) = ch.send(&Frame::empty(MessageType::Heartbeat, sid)) {
                break Err(StreamError::Bridge(e));
            }
            next_hb = now + HEARTBEAT_INTERVAL;
        }
        if now.duration_since(last_peer) > PEER_SILENCE_LIMIT {
            break Err(StreamError::AgentLost(format!(
                "no answer for {}s",
                PEER_SILENCE_LIMIT.as_secs()
            )));
        }

        let wait = if stdin.is_some() { 20 } else { 200 };
        match ch
            .frames
            .read_frame(Some(Instant::now() + Duration::from_millis(wait)), None)
        {
            Ok(f) if f.stream_id == sid => {
                last_peer = Instant::now();
                match f.msg_type {
                    MessageType::Stdout | MessageType::Stderr => on_output(f.msg_type, &f.payload),
                    MessageType::Exit => match ExitStatus::decode(&f.payload) {
                        Ok(st) => break Ok(st),
                        Err(e) => break Err(StreamError::Bridge(format!("bad Exit payload: {e}"))),
                    },
                    MessageType::Error => {
                        let e = ErrorPayload::decode(&f.payload)
                            .map(|p| format!("{:?}: {}", p.code, p.message))
                            .unwrap_or_else(|e| e.to_string());
                        eprintln!("wsb-bridge: remote error: {}", sanitize_line(&e));
                    }
                    MessageType::Heartbeat => {}
                    other => {
                        break Err(StreamError::Bridge(format!(
                            "unexpected {other:?} frame from agent"
                        )));
                    }
                }
            }
            Ok(f) if f.stream_id == SESSION_STREAM && f.msg_type == MessageType::Shutdown => {
                break Err(StreamError::AgentLost("agent shut down".into()));
            }
            Ok(f) if f.stream_id == SESSION_STREAM && f.msg_type == MessageType::Error => {
                if let Ok(p) = ErrorPayload::decode(&f.payload)
                    && matches!(
                        p.code,
                        ErrorCode::TransportLimit | ErrorCode::RotationFailed
                    )
                {
                    break Err(StreamError::Bridge(format!(
                        "{}; stop and restart the session",
                        sanitize_line(&p.message)
                    )));
                }
            }
            Ok(_) => {} // another client's stream
            Err(e) if e.is_timeout() => {}
            Err(ReadError::Frame(e)) => {
                break Err(StreamError::Bridge(format!(
                    "corrupt guest-to-host stream ({e}); stop the session"
                )));
            }
            Err(e) => break Err(StreamError::Bridge(e.to_string())),
        }
    };
    ch.save_checkpoint();
    match result {
        Ok(st) if cancelled => {
            let _ = st;
            Err(StreamError::Cancelled)
        }
        r => r,
    }
}

/// Send a heartbeat with `payload` on a fresh stream and wait for its echo.
pub fn ping(ch: &mut HostChannel, payload: &[u8], timeout: Duration) -> Result<Duration, String> {
    let sid = ch.alloc_stream()?;
    ping_on(ch, sid, payload, timeout)
}

pub fn ping_on(
    ch: &mut HostChannel,
    sid: u32,
    payload: &[u8],
    timeout: Duration,
) -> Result<Duration, String> {
    let t0 = Instant::now();
    ch.send(&Frame::new(MessageType::Heartbeat, sid, payload.to_vec()))?;
    let deadline = t0 + timeout;
    loop {
        match ch.frames.read_frame(Some(deadline), None) {
            Ok(f) if f.stream_id == sid && f.msg_type == MessageType::Heartbeat => {
                if f.payload != payload {
                    return Err("heartbeat echo mismatch".into());
                }
                return Ok(t0.elapsed());
            }
            Ok(_) => {}
            Err(e) if e.is_timeout() => return Err("no heartbeat answer (timeout)".into()),
            Err(e) => return Err(e.to_string()),
        }
    }
}

// ---------------------------------------------------------------------------
// Terminal output sanitization
// ---------------------------------------------------------------------------

/// Neutralize control characters (ESC, C0, DEL, UTF-8 encoded C1) so that a
/// sandboxed process cannot drive the host terminal with escape sequences.
pub fn sanitize_terminal(data: &[u8], out: &mut Vec<u8>) {
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        match b {
            b'\n' | b'\r' | b'\t' => out.push(b),
            0x00..=0x1f => {
                out.push(b'^');
                out.push(b + 0x40);
            }
            0x7f => out.extend_from_slice(b"^?"),
            0xc2 if matches!(data.get(i + 1), Some(0x80..=0x9f)) => {
                out.extend_from_slice(b"^?");
                i += 1;
            }
            _ => out.push(b),
        }
        i += 1;
    }
}

pub(crate) fn sanitize_line(s: &str) -> String {
    let mut v = Vec::new();
    sanitize_terminal(s.as_bytes(), &mut v);
    String::from_utf8_lossy(&v).into_owned()
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct StartOptions {
    pub mode: SessionMode,
    /// Manual mode: open the `.wsb` file automatically.
    pub launch: bool,
    pub agent_poll: PollConfig,
    pub max_file_size: u64,
    pub max_payload: u32,
    pub handshake_timeout: Duration,
    /// Agent kills a process whose client sent no heartbeat for this long.
    pub client_timeout: Duration,
    /// Enable networking in the sandbox (`--network`).
    pub network: bool,
    /// Extra host folders to expose read-only (`--map-ro`).
    pub map_ro: Vec<PathBuf>,
    /// Start the desktop agent (screen capture and input, `--desktop`).
    pub desktop: bool,
    pub desktop_width: u32,
    pub desktop_max_file_size: u64,
    /// Disk guard limits (`--min-free-space`, `--max-session-bytes`).
    pub guard: GuardLimits,
    /// Interval between two checks of the guard process.
    pub guard_interval: Duration,
}

impl Default for StartOptions {
    fn default() -> Self {
        Self {
            mode: SessionMode::Wsb,
            launch: true,
            agent_poll: PollConfig::default(),
            max_file_size: DEFAULT_MAX_FILE_SIZE,
            max_payload: DEFAULT_MAX_PAYLOAD,
            handshake_timeout: Duration::from_secs(120),
            client_timeout: Duration::from_secs(30),
            network: false,
            map_ro: Vec::new(),
            desktop: false,
            desktop_width: crate::protocol::desktop::DEFAULT_DESKTOP_WIDTH,
            desktop_max_file_size: DEFAULT_DESKTOP_MAX_FILE_SIZE,
            guard: GuardLimits::default(),
            guard_interval: guard::DEFAULT_INTERVAL,
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn agent_args(opts: &StartOptions, tx: &str, rx: &str, log: &str, poweroff: bool) -> String {
    let mut a = format!(
        "agent --tx \"{tx}\" --rx \"{rx}\" --log \"{log}\" --poll-min-ms {} --poll-max-ms {} --max-file-size {} --max-payload {} --client-timeout {}",
        opts.agent_poll.min.as_millis(),
        opts.agent_poll.max.as_millis(),
        opts.max_file_size,
        opts.max_payload,
        opts.client_timeout.as_secs()
    );
    if poweroff {
        a.push_str(" --poweroff-on-shutdown");
    }
    a
}

/// Is the recorded session still usable?
fn session_alive(st: &SessionState) -> bool {
    match st.mode {
        SessionMode::Wsb => sandbox::wsb_is_running(&st.sandbox_id).unwrap_or(false),
        _ => HostChannel::open(st.clone(), PollConfig::default())
            .and_then(|mut ch| ping(&mut ch, b"alive?", Duration::from_secs(3)))
            .is_ok(),
    }
}

pub fn start(opts: StartOptions) -> Result<(), String> {
    // Long-lived children (local agent, wsb.exe helpers) must not keep our
    // output pipes open.
    win::disable_std_handle_inheritance();
    let home = sandbox::home_dir().map_err(|e| format!("cannot prepare home directory: {e}"))?;
    let _lifecycle = wait_lifecycle(&home)?;
    if let Some(st) = SessionState::load(&home)? {
        if session_alive(&st) {
            return Err(format!(
                "a session is already active ({}); run `wsb-toolkit stop` first",
                st.root.display()
            ));
        }
        eprintln!("wsb-bridge: removing stale session {}", st.root.display());
        if let Err(e) = teardown(&home, &st, false, false) {
            return Err(format!("cannot remove stale session: {e}"));
        }
    }
    if opts.mode == SessionMode::Local && (opts.network || !opts.map_ro.is_empty()) {
        return Err("--network and --map-ro need a sandbox (not available with --local)".into());
    }
    if opts.desktop && opts.mode != SessionMode::Wsb {
        return Err("--desktop needs the default wsb.exe mode (not --manual or --local)".into());
    }
    let sandbox_opts = SandboxOptions {
        network: opts.network,
        read_only: sandbox::resolve_read_only_maps(&opts.map_ro, &home)?,
    };
    if opts.network {
        eprintln!(
            "wsb-bridge: WARNING: networking ENABLED in the sandbox (it can reach the network and possibly host services)"
        );
    }
    let min_cap = guard::min_session_bytes(
        opts.max_file_size,
        opts.desktop.then_some(opts.desktop_max_file_size),
    );
    if opts.guard.max_session_bytes < min_cap {
        return Err(format!(
            "--max-session-bytes must be at least {min_cap} (transport file limits + {} margin)",
            guard::fmt_bytes(guard::SESSION_BYTES_MARGIN)
        ));
    }
    guard::check_free_space(&home, opts.guard.min_free_space)?;
    guard::clear_last_stop(&home);
    if opts.mode == SessionMode::Wsb && !sandbox::wsb_available() {
        return Err(
            "wsb.exe (Windows Sandbox CLI) not found; use `start --manual` to open the generated .wsb file"
                .into(),
        );
    }

    let layout = SessionLayout::create(&home, "s").map_err(|e| format!("create session: {e}"))?;
    #[allow(clippy::type_complexity)]
    let prepared = (|| -> Result<(FileIdentity, FileIdentity, Option<DesktopState>), String> {
        layout
            .install_agent()
            .map_err(|e| format!("copy agent: {e}"))?;
        let (tx_id, rx_id) = create_channel_files(
            &layout.tx_file(),
            &layout.rx_file(),
            &layout.lock_file(),
            opts.max_file_size,
            opts.max_payload,
        )?;
        let desktop = if opts.desktop {
            let (tx_id, rx_id) = create_channel_files(
                &layout.desktop_tx_file(),
                &layout.desktop_rx_file(),
                &layout.desktop_lock_file(),
                opts.desktop_max_file_size,
                opts.max_payload,
            )?;
            Some(DesktopState {
                tx_id,
                rx_id,
                max_file_size: opts.desktop_max_file_size,
                width: opts.desktop_width,
                agent_pid: 0,
                agent_info: String::new(),
            })
        } else {
            None
        };
        let guest_args = agent_args(
            &opts,
            &format!(r"{GUEST_TX_DIR}\{}", sandbox::STREAM_FILE),
            &format!(r"{GUEST_RX_DIR}\{}", sandbox::STREAM_FILE),
            &format!(r"{GUEST_RX_DIR}\{}", sandbox::AGENT_LOG),
            true,
        );
        let logon = format!("\"{GUEST_AGENT_EXE}\" {guest_args}");
        fs::write(
            layout.wsb_file(),
            sandbox::sandbox_config_xml(&layout, &sandbox_opts, Some(&logon)),
        )
        .map_err(|e| e.to_string())?;
        Ok((tx_id, rx_id, desktop))
    })();
    let (tx_id, rx_id, desktop) = match prepared {
        Ok(v) => v,
        Err(e) => {
            // Nothing was started yet: only this process wrote in rx.
            let _ = sandbox::cleanup_session(&layout, &home, RxWriter::Stopped, Duration::ZERO);
            return Err(e);
        }
    };

    let mut state = SessionState {
        mode: opts.mode,
        sandbox_id: String::new(),
        root: layout.root.clone(),
        tx_id,
        rx_id,
        max_file_size: opts.max_file_size,
        max_payload: opts.max_payload,
        agent_pid: 0,
        agent_info: String::new(),
        created: unix_now(),
        sandbox: sandbox_opts.clone(),
        desktop,
        guard: None,
    };

    let wsb_agent_args = agent_args(
        &opts,
        &format!(r"{GUEST_TX_DIR}\{}", sandbox::STREAM_FILE),
        &format!(r"{GUEST_RX_DIR}\{}", sandbox::STREAM_FILE),
        &format!(r"{GUEST_RX_DIR}\{}", sandbox::AGENT_LOG),
        false,
    );
    // Wsb mode: what `wsb exec` said when it launched the agent.
    let launched = (|| -> Result<Option<sandbox::ExecOutput>, String> {
        match opts.mode {
            SessionMode::Wsb => {
                let t = Instant::now();
                let id =
                    sandbox::wsb_start(&sandbox::sandbox_config_xml(&layout, &sandbox_opts, None))?;
                eprintln!(
                    "wsb-bridge: sandbox {id} started in {:.1}s",
                    t.elapsed().as_secs_f64()
                );
                state.sandbox_id = id.clone();
                state.save(&home).map_err(|e| e.to_string())?;
                launch_wsb_agent(&id, &wsb_agent_args, sandbox::SPAWN_RETRY_FOR).map(Some)
            }
            SessionMode::Manual => {
                state.save(&home).map_err(|e| e.to_string())?;
                if opts.launch {
                    sandbox::launch_wsb_file(&layout.wsb_file())
                        .map_err(|e| format!("cannot launch WindowsSandbox.exe: {e}"))?;
                    eprintln!("wsb-bridge: opened {}", layout.wsb_file().display());
                } else {
                    eprintln!(
                        "wsb-bridge: open this file to start the sandbox: {}",
                        layout.wsb_file().display()
                    );
                }
                Ok(None)
            }
            SessionMode::Local => {
                state.save(&home).map_err(|e| e.to_string())?;
                eprintln!(
                    "wsb-bridge: WARNING: local test mode, commands will run ON THE HOST, not in a sandbox"
                );
                let args = vec![
                    "agent".to_string(),
                    "--tx".into(),
                    layout.tx_file().to_string_lossy().into_owned(),
                    "--rx".into(),
                    layout.rx_file().to_string_lossy().into_owned(),
                    "--log".into(),
                    layout.agent_log().to_string_lossy().into_owned(),
                    "--poll-min-ms".into(),
                    opts.agent_poll.min.as_millis().to_string(),
                    "--poll-max-ms".into(),
                    opts.agent_poll.max.as_millis().to_string(),
                    "--max-file-size".into(),
                    opts.max_file_size.to_string(),
                    "--max-payload".into(),
                    opts.max_payload.to_string(),
                    "--client-timeout".into(),
                    opts.client_timeout.as_secs().to_string(),
                ];
                Command::new(layout.agent_exe())
                    .args(args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
                    .spawn()
                    .map(|_| None)
                    .map_err(|e| format!("cannot start local agent: {e}"))
            }
        }
    })();

    // One line per launch of the agent by `wsb exec`, kept with the logs
    // of a failed start or of one that needed a relaunch.
    let mut launches: Vec<String> = Vec::new();
    let ready = launched
        .and_then(|first| match first {
            Some(out) => {
                launches.push(launch_line(1, None, &out));
                wait_wsb_agent(
                    &state,
                    opts.handshake_timeout,
                    &wsb_agent_args,
                    &mut launches,
                )
            }
            None => wait_handshake(&state, ChannelKind::Exec, opts.handshake_timeout),
        })
        .and_then(|hello| {
            state.agent_pid = hello.pid;
            state.agent_info = hello.info.clone();
            state.save(&home).map_err(|e| e.to_string())?;
            let desktop = if state.desktop.is_some() {
                Some(super::desktop::bring_up(&home, &mut state)?)
            } else {
                None
            };
            Ok((hello, desktop))
        })
        .and_then(|ready| {
            // The guard watches the session from now on, between commands
            // too. No guard, no session.
            let pid = guard::spawn(&state, opts.guard, opts.guard_interval)?;
            state.guard = Some(GuardState {
                pid,
                limits: opts.guard,
            });
            state.save(&home).map_err(|e| e.to_string())?;
            Ok(ready)
        });
    match ready {
        Ok((hello, desktop)) => {
            if launches.len() > 1 {
                // The cause of #50 is still unknown: what became of the
                // first agent is in agent.log, deleted at the next stop.
                // Kept only once the whole start succeeded: a later failure
                // keeps its own report, launches included.
                match keep_start_logs(&home, &state, StartOutcome::Relaunched, &launches) {
                    Ok(dir) => eprintln!(
                        "wsb-bridge: the agent answered after {} launches; logs kept in {}",
                        launches.len(),
                        dir.display()
                    ),
                    Err(k) => {
                        eprintln!("wsb-bridge: cannot keep the logs of the relaunched start: {k}")
                    }
                }
            }
            println!("session: {}", layout.root.display());
            match state.mode {
                SessionMode::Wsb => println!("sandbox id: {}", state.sandbox_id),
                m => println!("mode: {}", m.as_str()),
            }
            println!(
                "agent: pid {} protocol v{} {}",
                hello.pid,
                hello.selected_version,
                sanitize_line(&hello.info)
            );
            if state.mode.is_sandbox() {
                print_sandbox_options(&state.sandbox);
            }
            if let Some(d) = desktop {
                println!("desktop: {d}");
            }
            if let Some(g) = &state.guard {
                println!(
                    "disk guard: pid {}, min free space {}, session cap {}",
                    g.pid,
                    guard::fmt_bytes(g.limits.min_free_space),
                    guard::fmt_bytes(g.limits.max_session_bytes)
                );
            }
            println!("status: ready");
            Ok(())
        }
        Err(e) => {
            for (name, path) in [
                ("agent", layout.agent_log()),
                ("desktop agent", layout.desktop_log()),
            ] {
                if let Ok((tail, _)) = read_log_tail(&path, 4096)
                    && !tail.is_empty()
                {
                    eprintln!("--- {name} log ---");
                    eprintln!("{}", sanitize_line(&String::from_utf8_lossy(&tail)));
                }
            }
            // The cleanup deletes the session folder, logs included.
            match keep_start_logs(&home, &state, StartOutcome::Failed(&e), &launches) {
                Ok(dir) => eprintln!(
                    "wsb-bridge: logs of the failed start kept in {}",
                    dir.display()
                ),
                Err(k) => eprintln!("wsb-bridge: cannot keep the logs of the failed start: {k}"),
            }
            eprintln!("wsb-bridge: start failed, cleaning up");
            if let Err(c) = teardown(&home, &state, false, false) {
                eprintln!("wsb-bridge: cleanup incomplete: {c}");
            }
            Err(e)
        }
    }
}

/// Create a transport file pair and its lock file, and write the host Hello.
fn create_channel_files(
    tx: &Path,
    rx: &Path,
    lock: &Path,
    max_file_size: u64,
    max_payload: u32,
) -> Result<(FileIdentity, FileIdentity), String> {
    let tx_id = create_transport_file(tx, H2G_FORMAT, max_file_size).map_err(|e| e.to_string())?;
    let rx_id = create_transport_file(rx, G2H_FORMAT, max_file_size).map_err(|e| e.to_string())?;
    fs::write(lock, [0u8; 16]).map_err(|e| e.to_string())?;
    let mut w = FileWriter::open(tx, H2G_FORMAT, max_file_size, false, true, Some(tx_id))
        .map_err(|e| e.to_string())?;
    let hello = Hello {
        min_version: MIN_SUPPORTED_VERSION,
        max_version: MAX_SUPPORTED_VERSION,
        selected_version: 0,
        pid: std::process::id(),
        max_payload,
        info: format!("host wsb-bridge {}", env!("CARGO_PKG_VERSION")),
    };
    write_frame(
        &mut w,
        &Frame::new(MessageType::Hello, SESSION_STREAM, hello.encode()),
        max_payload,
    )
    .map_err(|e| e.to_string())?;
    Ok((tx_id, rx_id))
}

/// Value of the `build=` field of an agent's hello info (`key=value;...`).
pub fn hello_build_id(info: &str) -> Option<&str> {
    info.split(';').find_map(|kv| kv.strip_prefix("build="))
}

/// The host and the agent must come from the same sources: the agent is a
/// separate executable copied from next to the host one, so a stale or
/// foreign copy is refused here.
pub fn check_agent_build(info: &str) -> Result<(), String> {
    match hello_build_id(info) {
        Some(id) if id == crate::BUILD_ID => Ok(()),
        Some(id) => Err(format!(
            "agent build {} does not match host build {}; use the {} built with this host",
            sanitize_line(id),
            crate::BUILD_ID,
            crate::AGENT_EXE_NAME
        )),
        None => Err(format!(
            "agent did not report its build; use the {} built with this host",
            crate::AGENT_EXE_NAME
        )),
    }
}

pub fn wait_handshake(
    state: &SessionState,
    kind: ChannelKind,
    timeout: Duration,
) -> Result<Hello, String> {
    let mut frames = hello_reader(state, kind)?;
    read_hello(&mut frames, Instant::now() + timeout)?
        .ok_or_else(|| format!("agent did not answer within {}s", timeout.as_secs()))
}

/// Without the agent's Hello this long after launching it, `start` launches
/// the SYSTEM agent again (#50). The Hello normally comes about 2 s after
/// the launch.
const AGENT_RELAUNCH_AFTER: Duration = Duration::from_secs(20);
/// Launches of the SYSTEM agent by `start`, the first one included.
const MAX_AGENT_LAUNCHES: u32 = 3;

/// End of the next wait for the agent's Hello, and whether to launch the
/// agent again if that wait ends without it. The last wait runs to the
/// handshake deadline.
fn hello_wait_slice(now: Instant, deadline: Instant, launches: u32) -> (Instant, bool) {
    let next = now + AGENT_RELAUNCH_AFTER;
    if launches < MAX_AGENT_LAUNCHES && next < deadline {
        (next, true)
    } else {
        (deadline, false)
    }
}

/// Wait for the Hello of the SYSTEM agent of a `wsb` session, launched once
/// already with `args`. Now and then the agent never answers although
/// `wsb exec` succeeded, and the next start works (#50): a silent agent is
/// launched again, up to [`MAX_AGENT_LAUNCHES`] in all, within `timeout`
/// (the `wsb exec` of a relaunch included).
/// A launch while an earlier agent still runs is harmless: the agent
/// serves a transport only if it holds its instance mutex, the other one
/// exits. The reader is kept, so a Hello written meanwhile is not missed.
/// Each launch is recorded in `launches`.
fn wait_wsb_agent(
    state: &SessionState,
    timeout: Duration,
    args: &str,
    launches: &mut Vec<String>,
) -> Result<Hello, String> {
    let start = Instant::now();
    let deadline = start + timeout;
    let mut frames = hello_reader(state, ChannelKind::Exec)?;
    let mut count = 1;
    loop {
        let (until, relaunch) = hello_wait_slice(Instant::now(), deadline, count);
        if let Some(h) = read_hello(&mut frames, until)? {
            return Ok(h);
        }
        if !relaunch {
            return Err(format!(
                "agent did not answer within {}s ({count} launch(es) of the agent)",
                timeout.as_secs()
            ));
        }
        count += 1;
        eprintln!(
            "wsb-bridge: agent did not answer within {}s, launching it again ({count}/{MAX_AGENT_LAUNCHES})",
            AGENT_RELAUNCH_AFTER.as_secs()
        );
        // Within the handshake timeout, not the 60 s of a first launch: a
        // relaunch must not keep `start` past its deadline.
        let out = launch_wsb_agent(
            &state.sandbox_id,
            args,
            deadline.saturating_duration_since(Instant::now()),
        )
        .map_err(|e| format!("cannot launch the agent again (launch {count}): {e}"))?;
        launches.push(launch_line(count, Some(start.elapsed()), &out));
    }
}

/// Launch the SYSTEM agent of sandbox `id` with `args` by `wsb exec`
/// (retried for `retry_for`). The command first checks that the tx file is
/// visible, and ends only once the agent wrote its log, or about 10 s
/// later: an agent whose launching command had already ended sometimes
/// died while its DLLs initialised, before its first log line (#50).
fn launch_wsb_agent(
    id: &str,
    args: &str,
    retry_for: Duration,
) -> Result<sandbox::ExecOutput, String> {
    sandbox::wsb_spawn_detached_output(
        id,
        GUEST_AGENT_EXE,
        args,
        Some(&guest_tx_file()),
        Some(&guest_agent_log()),
        retry_for,
    )
}

/// Guest path of the host-to-guest transport file. Each launch of the agent
/// checks that it is visible first (#50): a launch before the mapped
/// folders are visible would leave the agent without its files and log.
fn guest_tx_file() -> String {
    format!(r"{GUEST_TX_DIR}\{}", sandbox::STREAM_FILE)
}

/// Guest path of the SYSTEM agent's log, written once the agent runs.
fn guest_agent_log() -> String {
    format!(r"{GUEST_RX_DIR}\{}", sandbox::AGENT_LOG)
}

/// The line of `start.txt` for launch `n` of the agent, `at` after the
/// first wait for its Hello began (`None`: the first launch).
fn launch_line(n: u32, at: Option<Duration>, out: &sandbox::ExecOutput) -> String {
    let seen = match out.exit_code() {
        Some(0) => "tx file visible, agent log written",
        Some(sandbox::WAIT_MISSING) => "tx file visible, agent log NOT written",
        Some(sandbox::PROBE_MISSING) => "tx file NOT visible",
        _ => "unknown",
    };
    let when = at
        .map(|d| format!(" at {:.1}s", d.as_secs_f64()))
        .unwrap_or_default();
    format!("launch {n}{when}: {seen} in the guest; {out}")
}

/// Folder of the bridge home that keeps the logs of the last failed starts,
/// and of the last starts that needed the agent launched again.
pub const FAILED_STARTS_DIR: &str = "failed-starts";
/// Starts kept in [`FAILED_STARTS_DIR`]; the oldest are removed.
const MAX_FAILED_STARTS: usize = 10;
/// Bytes kept from the end of each agent log of a kept start.
const MAX_KEPT_LOG: u64 = 64 * 1024;

/// The last `max` bytes of a log the sandbox wrote in `rx\`, and its size.
/// The sandbox controls `rx\`: a link, a junction or a folder in place of
/// the log is refused, never followed.
fn read_log_tail(path: &Path, max: u64) -> io::Result<(Vec<u8>, u64)> {
    let mut f = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let info = win::file_info(&f)?;
    if info.is_reparse_point() || info.attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        return Err(io::Error::other("not a plain file"));
    }
    f.seek(SeekFrom::Start(info.size.saturating_sub(max)))?;
    let mut tail = Vec::new();
    f.take(max).read_to_end(&mut tail)?;
    Ok((tail, info.size))
}

/// A folder, not a link or junction to one.
fn is_plain_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|md| md.is_dir() && md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
        .unwrap_or(false)
}

/// Why the logs of a start are kept.
#[derive(Debug, Clone, Copy)]
enum StartOutcome<'a> {
    /// The start failed with this error.
    Failed(&'a str),
    /// The agent answered, but only after a relaunch.
    Relaunched,
}

/// Copy what explains a failed start, or one that needed the agent launched
/// again, into `<home>\failed-starts\<session>\` (#50): `start.txt` (the
/// outcome, each launch of the agent by `wsb exec`) and the end of each
/// agent log. A failed start is copied before the cleanup deletes the
/// session folder, a relaunched one once the whole start succeeded (before
/// a stop deletes it). Only the last
/// [`MAX_FAILED_STARTS`] are kept.
fn keep_start_logs(
    home: &Path,
    st: &SessionState,
    outcome: StartOutcome<'_>,
    launches: &[String],
) -> io::Result<PathBuf> {
    let dir = home.join(FAILED_STARTS_DIR);
    match fs::create_dir(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    if !is_plain_dir(&dir) {
        return Err(io::Error::other(format!(
            "{} is not a plain folder",
            dir.display()
        )));
    }
    prune_failed_starts(&dir, MAX_FAILED_STARTS - 1);
    let layout = st.layout();
    let name = layout
        .root
        .file_name()
        .ok_or_else(|| io::Error::other("the session folder has no name"))?;
    let dest = dir.join(name);
    fs::create_dir(&dest)?;

    let mut report = match outcome {
        StartOutcome::Failed(error) => format!(
            "# failed start of {}\nerror: {}\n",
            layout.root.display(),
            sanitize_line(error)
        ),
        StartOutcome::Relaunched => format!(
            "# start of {}\noutcome: the agent answered after {} launches\n",
            layout.root.display(),
            launches.len()
        ),
    };
    report.push_str(&format!(
        "mode: {}\nsandbox id: {}\nhost build: {}\n",
        st.mode.as_str(),
        if st.sandbox_id.is_empty() {
            "-"
        } else {
            &st.sandbox_id
        },
        crate::BUILD_ID
    ));
    for l in launches {
        report.push_str(&sanitize_line(l));
        report.push('\n');
    }
    report.push_str("# the logs kept next to this file were written in the sandbox: untrusted\n");
    let mut logs = vec![layout.agent_log()];
    if st.desktop.is_some() {
        logs.push(layout.desktop_log());
    }
    for path in logs {
        let Some(file) = path.file_name() else {
            continue;
        };
        let line = match read_log_tail(&path, MAX_KEPT_LOG) {
            Ok((tail, size)) => {
                fs::write(dest.join(file), &tail)?;
                format!("last {} of {size} bytes kept", tail.len())
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => "absent".to_string(),
            Err(e) => format!("not kept ({e})"),
        };
        report.push_str(&format!("{}: {line}\n", file.to_string_lossy()));
    }
    fs::write(dest.join("start.txt"), report)?;
    Ok(dest)
}

/// Remove the oldest failed starts kept in `dir` so that at most `keep`
/// remain. Their names are session names, which start with the creation
/// time: sorted by name, the oldest come first.
fn prune_failed_starts(dir: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut kept: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| is_plain_dir(p))
        .collect();
    kept.sort();
    let excess = kept.len().saturating_sub(keep);
    for p in kept.into_iter().take(excess) {
        let _ = fs::remove_dir_all(p);
    }
}

/// Reader of the guest-to-host file of a channel, from its start: where the
/// agent writes its Hello.
fn hello_reader(state: &SessionState, kind: ChannelKind) -> Result<FrameReader, String> {
    let files = channel_files(state, kind)?;
    let reader = FileReader::open(
        &files.rx,
        G2H_FORMAT,
        PollConfig::adaptive(Duration::from_millis(5), Duration::from_millis(100)),
        files.max_file_size,
        false,
        Some(files.rx_id),
    )
    .map_err(|e| e.to_string())?;
    Ok(FrameReader::new(reader, state.max_payload))
}

/// Read and check the agent's Hello. `None` when `deadline` passed first:
/// the reader can be used again for a later deadline.
fn read_hello(frames: &mut FrameReader, deadline: Instant) -> Result<Option<Hello>, String> {
    let f = match frames.read_frame(Some(deadline), Some(win::ctrl_c_flag())) {
        Ok(f) => f,
        Err(ReadError::Transport(TransportError::TimedOut)) => return Ok(None),
        Err(e) => return Err(format!("waiting for agent hello: {e}")),
    };
    match f.msg_type {
        MessageType::Hello if f.stream_id == SESSION_STREAM => {
            let h = Hello::decode(&f.payload).map_err(|e| e.to_string())?;
            if !(MIN_SUPPORTED_VERSION..=MAX_SUPPORTED_VERSION).contains(&h.selected_version) {
                return Err(format!(
                    "agent selected unsupported version {}",
                    h.selected_version
                ));
            }
            check_agent_build(&h.info)?;
            Ok(Some(h))
        }
        MessageType::Error => {
            let p = ErrorPayload::decode(&f.payload).map_err(|e| e.to_string())?;
            Err(format!(
                "agent refused the session: {}",
                sanitize_line(&p.message)
            ))
        }
        t => Err(format!("unexpected first frame from agent: {t:?}")),
    }
}

/// How long `teardown` waits for the local agent to exit.
const LOCAL_AGENT_EXIT_WAIT: Duration = Duration::from_secs(10);

/// Stop the agent and the sandbox, then delete the session directory.
/// Returns the quarantine folder that received what the sandbox left in
/// `rx\` and could not be removed, if any.
/// Stop a session and remove its files. With `require_stopped` (the disk
/// guard), nothing is removed and an error is returned unless the stop is
/// confirmed: the sandbox is gone, the local agent exited, or the manual
/// sandbox's agent acknowledged the power-off. The session then stays active
/// and the caller retries.
fn teardown(
    home: &Path,
    st: &SessionState,
    graceful: bool,
    require_stopped: bool,
) -> Result<Option<PathBuf>, String> {
    if graceful && st.desktop.is_some() {
        let acked = HostChannel::open_kind(st.clone(), ChannelKind::Desktop, PollConfig::default())
            .and_then(|mut ch| shutdown_agent(&mut ch, Duration::from_secs(5)))
            .unwrap_or(false);
        eprintln!(
            "wsb-bridge: desktop agent shutdown {}",
            if acked {
                "acknowledged"
            } else {
                "not acknowledged"
            }
        );
    }
    let mut acked = false;
    if graceful && let Ok(mut ch) = HostChannel::open(st.clone(), PollConfig::default()) {
        acked = shutdown_agent(&mut ch, Duration::from_secs(10)).unwrap_or(false);
        eprintln!(
            "wsb-bridge: agent shutdown {}",
            if acked {
                "acknowledged"
            } else {
                "not acknowledged"
            }
        );
    }
    // `rx\` is removed with its sub-folders only once nothing can write
    // into it any more.
    let writer = match st.mode {
        SessionMode::Wsb if !st.sandbox_id.is_empty() => {
            sandbox::wsb_stop(&st.sandbox_id, Duration::from_secs(60))?;
            eprintln!("wsb-bridge: sandbox {} stopped", st.sandbox_id);
            RxWriter::Stopped
        }
        // `wsb start` never returned an id: no known sandbox to wait for.
        SessionMode::Wsb => RxWriter::MaybeRunning,
        SessionMode::Manual => {
            if acked {
                eprintln!("wsb-bridge: agent is powering off the sandbox window");
            } else {
                eprintln!("wsb-bridge: close the Windows Sandbox window if it is still open");
            }
            RxWriter::MaybeRunning
        }
        SessionMode::Local if win::wait_pid_exit(st.agent_pid, LOCAL_AGENT_EXIT_WAIT) => {
            RxWriter::Stopped
        }
        SessionMode::Local => RxWriter::MaybeRunning,
    };
    let confirmed = writer == RxWriter::Stopped || (st.mode == SessionMode::Manual && acked);
    if require_stopped && !confirmed {
        return Err(match st.mode {
            SessionMode::Manual => "the manual sandbox did not confirm the power-off: close the Windows Sandbox window, then run `wsb-toolkit stop`".into(),
            _ => "the stop of the sandbox or agent could not be confirmed".into(),
        });
    }
    let retry = if st.mode == SessionMode::Manual {
        120
    } else {
        30
    };
    let quarantined =
        sandbox::cleanup_session(&st.layout(), home, writer, Duration::from_secs(retry))?;
    if let Some(q) = &quarantined {
        eprintln!(
            "wsb-bridge: WARNING: files the sandbox left in rx could not be removed and were moved to {}; they are untrusted: do not open them, delete the folder by hand",
            q.display()
        );
    }
    if !SessionState::remove_if_current(home, st) {
        eprintln!(
            "wsb-bridge: session state left in place: it no longer describes {}",
            st.root.display()
        );
    }
    Ok(quarantined)
}

/// Stop a session and remove its files (used by the disk guard). Fails,
/// leaving the session active, unless the stop is confirmed (see
/// `teardown`). Returns the quarantine folder of what could not be removed,
/// if any.
pub(crate) fn stop_session(
    home: &Path,
    st: &SessionState,
    graceful: bool,
) -> Result<Option<PathBuf>, String> {
    teardown(home, st, graceful, true)
}

/// Send Shutdown and wait for its echo.
fn shutdown_agent(ch: &mut HostChannel, wait: Duration) -> Result<bool, String> {
    ch.send(&Frame::empty(MessageType::Shutdown, SESSION_STREAM))?;
    let deadline = Instant::now() + wait;
    loop {
        match ch.frames.read_frame(Some(deadline), None) {
            Ok(f) if f.stream_id == SESSION_STREAM && f.msg_type == MessageType::Shutdown => {
                return Ok(true);
            }
            Ok(_) => {}
            Err(_) => return Ok(false),
        }
    }
}

pub fn stop() -> Result<(), String> {
    let home = sandbox::home_dir().map_err(|e| e.to_string())?;
    let _lifecycle = wait_lifecycle(&home)?;
    let st = SessionState::load(&home)?.ok_or_else(|| match guard::last_stop(&home) {
        Some(why) => format!("no active session (last {why})"),
        None => "no active session".into(),
    })?;
    teardown(&home, &st, true, false)?;
    println!("session stopped and cleaned up");
    Ok(())
}

/// Current segment of a channel and the length of its files.
#[derive(Debug, Default)]
pub struct TransportUsage {
    pub segment: Option<u64>,
    pub tx: Option<u64>,
    pub rx: Option<u64>,
}

pub fn transport_usage(st: &SessionState, kind: ChannelKind) -> TransportUsage {
    let mut u = TransportUsage::default();
    let Ok(files) = channel_files(st, kind) else {
        return u;
    };
    let Ok(lock) = open_lock(&files) else {
        return u;
    };
    let Ok(mut g) = LockGuard::new(&lock) else {
        return u;
    };
    let Ok(seg) = g.read_u64(LOCK_SEGMENT) else {
        return u;
    };
    u.segment = Some(seg);
    let Ok((tx_id, rx_id)) = segment_ids(&mut g, &files, seg) else {
        return u;
    };
    let open = |base: &Path, format, id| {
        FileReader::open(
            &segment_path(base, seg),
            format,
            PollConfig::default(),
            files.max_file_size,
            false,
            Some(id),
        )
    };
    u.tx = open(&files.tx, H2G_FORMAT, tx_id)
        .and_then(|mut r| r.committed())
        .ok()
        .flatten();
    u.rx = open(&files.rx, G2H_FORMAT, rx_id)
        .and_then(|r| r.file_len())
        .ok();
    u
}

pub fn load_session() -> Result<SessionState, String> {
    let home = sandbox::home_dir().map_err(|e| e.to_string())?;
    SessionState::load(&home)?.ok_or_else(|| match guard::last_stop(&home) {
        Some(why) => format!("no active session; run `wsb-toolkit start` (last {why})"),
        None => "no active session; run `wsb-toolkit start`".into(),
    })
}

fn print_sandbox_options(o: &SandboxOptions) {
    println!(
        "network: {}",
        if o.network { "ENABLED" } else { "disabled" }
    );
    for m in &o.read_only {
        println!("mapped read-only: {} -> {}", m.host.display(), m.guest);
    }
}

pub fn status() -> Result<bool, String> {
    let st = load_session()?;
    println!("session: {}", st.root.display());
    println!("mode: {}", st.mode.as_str());
    if st.mode == SessionMode::Wsb {
        let running = sandbox::wsb_is_running(&st.sandbox_id)?;
        println!(
            "sandbox: {} ({})",
            st.sandbox_id,
            if running { "running" } else { "NOT RUNNING" }
        );
        if !running {
            return Ok(false);
        }
    }
    println!(
        "agent: pid {} {}",
        st.agent_pid,
        sanitize_line(&st.agent_info)
    );
    if st.mode.is_sandbox() {
        print_sandbox_options(&st.sandbox);
    }
    let usage = transport_usage(&st, ChannelKind::Exec);
    let show = |v: Option<u64>| v.map(|n| format!("{n} B")).unwrap_or_else(|| "?".into());
    println!(
        "transport: segment {}, host->guest {}, guest->host {} (limit {} B each)",
        usage
            .segment
            .map(|n| n.to_string())
            .unwrap_or_else(|| "?".into()),
        show(usage.tx),
        show(usage.rx),
        st.max_file_size
    );
    let guard_ok = print_guard_status(&st);
    let desktop_ok = if st.desktop.is_some() {
        super::desktop::print_status(&st)
    } else {
        true
    };
    let mut ch = HostChannel::open(st, PollConfig::default())?;
    let r = ping(&mut ch, b"status", Duration::from_secs(5));
    ch.save_checkpoint();
    match r {
        Ok(rtt) => {
            println!("heartbeat: ok (rtt {:.2} ms)", rtt.as_secs_f64() * 1e3);
            Ok(desktop_ok && guard_ok)
        }
        Err(e) => {
            println!("heartbeat: FAILED ({e})");
            Ok(false)
        }
    }
}

/// Prints the disk guard line of `status`. False if the guard is missing or
/// a limit is crossed.
fn print_guard_status(st: &SessionState) -> bool {
    let Some(g) = &st.guard else {
        println!("disk guard: none (session started by an older build)");
        return false;
    };
    let running = guard::is_running(&st.root);
    let now = match guard::check(&st.root, &st.layout().rx_dir(), g.limits) {
        guard::Verdict::Ok { free, usage } => format!(
            "free space {} (min {}), session {} of {}",
            guard::fmt_bytes(free),
            guard::fmt_bytes(g.limits.min_free_space),
            guard::fmt_bytes(usage.bytes),
            guard::fmt_bytes(g.limits.max_session_bytes)
        ),
        guard::Verdict::Violation(r) => format!("LIMIT CROSSED: {r}"),
    };
    println!(
        "disk guard: pid {} ({}), {now}",
        g.pid,
        if running { "running" } else { "NOT RUNNING" }
    );
    running && !now.starts_with("LIMIT")
}

pub struct ExecCliOptions {
    pub request: ExecRequest,
    pub forward_stdin: bool,
    pub raw_output: bool,
}

/// `exec` command. Returns the process exit code for the CLI.
pub fn exec(opts: ExecCliOptions) -> i32 {
    let st = match load_session() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("wsb-bridge: {e}");
            return EXIT_BRIDGE_ERROR;
        }
    };
    let mut ch = match HostChannel::open(st, PollConfig::default()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("wsb-bridge: {e}");
            return EXIT_BRIDGE_ERROR;
        }
    };
    win::install_ctrl_c_handler();

    let stdin = opts.forward_stdin.then(|| {
        let (tx, rx) = mpsc::channel::<Option<Vec<u8>>>();
        std::thread::spawn(move || {
            let mut input = io::stdin().lock();
            let mut buf = vec![0u8; 32 * 1024];
            loop {
                match input.read(&mut buf) {
                    Ok(0) | Err(_) => {
                        let _ = tx.send(None);
                        break;
                    }
                    Ok(n) => {
                        if tx.send(Some(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        rx
    });

    let sanitize_out = !opts.raw_output && io::stdout().is_terminal();
    let sanitize_err = !opts.raw_output && io::stderr().is_terminal();
    let mut scratch = Vec::new();
    let mut on_output = |t: MessageType, data: &[u8]| {
        let (sanitize, w): (bool, &mut dyn Write) = if t == MessageType::Stdout {
            (sanitize_out, &mut io::stdout())
        } else {
            (sanitize_err, &mut io::stderr())
        };
        if sanitize {
            scratch.clear();
            sanitize_terminal(data, &mut scratch);
            let _ = w.write_all(&scratch);
        } else {
            let _ = w.write_all(data);
        }
        let _ = w.flush();
    };
    let res = run_stream(
        &mut ch,
        StreamOptions {
            request: opts.request,
            stdin,
            cancel: Some(win::ctrl_c_flag()),
        },
        &mut on_output,
    );
    match res {
        Ok(st) => match st.reason {
            ExitReason::Exited => st.code,
            ExitReason::TimedOut => {
                eprintln!("wsb-bridge: remote process killed: timeout expired");
                EXIT_TIMEOUT
            }
            ExitReason::Killed => {
                eprintln!("wsb-bridge: remote process killed");
                EXIT_CANCELLED
            }
            ExitReason::SpawnFailed => {
                eprintln!("wsb-bridge: remote process could not be started");
                EXIT_SPAWN_FAILED
            }
            r => {
                eprintln!("wsb-bridge: remote process stopped ({r:?})");
                EXIT_BRIDGE_ERROR
            }
        },
        Err(StreamError::Timeout) => {
            eprintln!("wsb-bridge: {}", StreamError::Timeout);
            EXIT_TIMEOUT
        }
        Err(StreamError::Cancelled) => {
            eprintln!("wsb-bridge: cancelled");
            EXIT_CANCELLED
        }
        Err(e) => {
            eprintln!("wsb-bridge: {e}");
            EXIT_BRIDGE_ERROR
        }
    }
}

/// `put` command options.
#[derive(Debug, Clone)]
pub struct PutOptions {
    /// Host file, chosen by the host caller.
    pub source: PathBuf,
    /// Name in the staging folder; the source file name by default.
    pub name: Option<String>,
    /// Largest accepted source file.
    pub max_size: u64,
}

/// Most output kept from the agent helper commands (`check-staged`,
/// `export-file`: one short line expected).
const CHECK_OUTPUT_LIMIT: usize = 4096;

/// Time allowed to the guest check: a minute plus 20 MiB/s of hashing.
fn check_timeout_ms(size: u64) -> u32 {
    let secs = 60 + size / (20 * 1024 * 1024);
    u32::try_from(secs.saturating_mul(1000)).unwrap_or(u32::MAX)
}

/// Path of the agent executable as the agent host sees it.
fn agent_program(st: &SessionState) -> String {
    if st.mode.is_sandbox() {
        GUEST_AGENT_EXE.to_string()
    } else {
        st.layout().agent_exe().to_string_lossy().into_owned()
    }
}

/// Run one `wsb-agent` helper command (`args` after the executable) through
/// the exec channel and return its standard output, kept up to
/// [`CHECK_OUTPUT_LIMIT`]. Fails unless it exits with code 0; `what` says
/// what the sandbox failed to do.
fn run_agent_helper(
    st: &SessionState,
    args: Vec<String>,
    timeout_ms: u32,
    what: &str,
) -> Result<String, String> {
    let request = ExecRequest {
        mode: crate::protocol::ExecMode::Direct,
        timeout_ms,
        cwd: None,
        args: std::iter::once(agent_program(st)).chain(args).collect(),
    };
    let mut ch = HostChannel::open(st.clone(), PollConfig::default())?;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut on_output = |t: MessageType, data: &[u8]| {
        let buf = if t == MessageType::Stdout {
            &mut out
        } else {
            &mut err
        };
        let room = CHECK_OUTPUT_LIMIT.saturating_sub(buf.len());
        buf.extend_from_slice(&data[..data.len().min(room)]);
    };
    let status = run_stream(
        &mut ch,
        StreamOptions {
            request,
            stdin: None,
            cancel: Some(win::ctrl_c_flag()),
        },
        &mut on_output,
    )
    .map_err(|e| format!("{what} in the sandbox: {e}"))?;
    if status.reason == ExitReason::Exited && status.code == 0 {
        return Ok(String::from_utf8_lossy(&out).into_owned());
    }
    // Sandbox output: shown neutralized, never interpreted.
    let why = String::from_utf8_lossy(if err.is_empty() { &out } else { &err }).into_owned();
    Err(format!(
        "the sandbox could not {what} ({:?}, code {}): {}",
        status.reason,
        status.code,
        sanitize_line(why.trim())
    ))
}

/// Announce a staged file to the agent: run `wsb-agent check-staged` in the
/// sandbox, which opens the file once, by its announced name, and checks
/// its size and hash. Succeeds only on exit code 0 with the expected line.
fn check_staged(st: &SessionState, staged: &Staged, reader_path: &str) -> Result<(), String> {
    let what = "verify the staged file";
    let sha = crate::sha256::to_hex(&staged.sha256);
    let out = run_agent_helper(
        st,
        vec![
            "check-staged".into(),
            "--path".into(),
            reader_path.to_string(),
            "--size".into(),
            staged.size.to_string(),
            "--sha256".into(),
            sha.clone(),
        ],
        check_timeout_ms(staged.size),
        what,
    )?;
    if out.trim_end() == format!("ok {} {sha}", staged.size) {
        return Ok(());
    }
    Err(format!(
        "the sandbox could not {what}: unexpected answer {}",
        sanitize_line(out.trim())
    ))
}

/// `put` command: copy a host file into the staging folder of the session
/// and have the sandbox verify it. Prints the path to use in the sandbox,
/// the size and the SHA-256.
pub fn put(opts: PutOptions) -> Result<(), String> {
    let st = load_session()?;
    let name = match opts.name {
        Some(n) => n,
        None => staging::default_name(&opts.source)?,
    };
    let limits = PutLimits {
        max_size: opts.max_size,
        min_free_space: st
            .guard
            .map(|g| g.limits.min_free_space)
            .unwrap_or_else(|| GuardLimits::default().min_free_space),
    };
    let layout = st.layout();
    let staged = staging::stage_file(&layout.staging_dir(), &opts.source, &name, limits)?;
    // The local test agent runs on the host: it reads the host path.
    let reader_path = if st.mode.is_sandbox() {
        staged.path_under(GUEST_STAGING_DIR)
    } else {
        staged.host_path.to_string_lossy().into_owned()
    };
    win::install_ctrl_c_handler();
    if let Err(e) = check_staged(&st, &staged, &reader_path) {
        staging::discard(&layout.staging_dir().join(&staged.transfer));
        return Err(e);
    }
    println!("path: {reader_path}");
    println!("size: {}", staged.size);
    println!("sha256: {}", crate::sha256::to_hex(&staged.sha256));
    Ok(())
}

/// `get` command options.
#[derive(Debug, Clone)]
pub struct GetOptions {
    /// File inside the sandbox (in local mode: a host path read by the
    /// local agent).
    pub guest_path: String,
    /// Host folder to move the file to, named by the host caller; `None`
    /// keeps it in the quarantine folder.
    pub host_dir: Option<PathBuf>,
    /// Largest accepted file.
    pub max_size: u64,
}

/// `get` command: have the agent copy a sandbox file into `rx\out`, check
/// it on the host and copy it into the quarantine folder of the session
/// (`<home>\quarantine\<session>-get`), then move it to `host_dir` if one
/// is given. Prints the host path, the size and the SHA-256. The file is
/// never opened or run by the host.
pub fn get(opts: GetOptions) -> Result<(), String> {
    let st = load_session()?;
    let name = retrieve::guest_file_name(&opts.guest_path)?;
    if let Some(dir) = &opts.host_dir {
        // Checked before the transfer, again when the file is moved.
        if !dir.is_dir() {
            return Err(format!("{}: not a folder", dir.display()));
        }
    }
    let home = sandbox::home_dir().map_err(|e| e.to_string())?;
    let layout = st.layout();
    let session = layout
        .root
        .file_name()
        .ok_or("the session folder has no name")?
        .to_string_lossy()
        .into_owned();
    let quarantine = home
        .join(sandbox::QUARANTINE_DIR)
        .join(format!("{session}-get"));
    let limits = GetLimits {
        max_size: opts.max_size,
        min_free_space: st
            .guard
            .map(|g| g.limits.min_free_space)
            .unwrap_or_else(|| GuardLimits::default().min_free_space),
    };
    let transfer = retrieve::new_transfer_id();
    // The local test agent runs on the host: it writes the host path.
    let out_arg = if st.mode.is_sandbox() {
        format!(r"{GUEST_OUT_DIR}\{transfer}")
    } else {
        layout
            .out_dir()
            .join(&transfer)
            .to_string_lossy()
            .into_owned()
    };
    win::install_ctrl_c_handler();
    let what = "export the file";
    let answer = run_agent_helper(
        &st,
        vec![
            "export-file".into(),
            "--path".into(),
            opts.guest_path.clone(),
            "--out".into(),
            out_arg,
            "--name".into(),
            name.clone(),
            "--max-size".into(),
            opts.max_size.to_string(),
        ],
        check_timeout_ms(opts.max_size),
        what,
    )?;
    let announced = retrieve::parse_announce(&answer).map_err(|e| {
        format!(
            "the sandbox could not {what}: {e}: {}",
            sanitize_line(answer.trim())
        )
    })?;
    let received = retrieve::take_into_quarantine(
        &layout.out_dir(),
        &transfer,
        &name,
        &announced,
        &quarantine,
        limits,
    )
    .map_err(|e| format!("received file refused: {e}"))?;
    let path = match &opts.host_dir {
        Some(dir) => retrieve::release(&received, dir)?,
        None => received.path,
    };
    println!("path: {}", path.display());
    println!("size: {}", received.size);
    println!("sha256: {}", crate::sha256::to_hex(&received.sha256));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_timeout_grows_with_size() {
        assert_eq!(check_timeout_ms(0), 60_000);
        assert_eq!(check_timeout_ms(1024 * 1024 * 1024), 111_000);
        assert_eq!(check_timeout_ms(u64::MAX), u32::MAX);
    }

    #[test]
    fn silent_agent_is_launched_again_within_the_handshake_timeout() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(120);
        // Launches 2 and 3 after 20 s of silence each, then the last wait
        // runs to the deadline.
        assert_eq!(
            hello_wait_slice(t0, deadline, 1),
            (t0 + AGENT_RELAUNCH_AFTER, true)
        );
        let t1 = t0 + AGENT_RELAUNCH_AFTER;
        assert_eq!(
            hello_wait_slice(t1, deadline, 2),
            (t1 + AGENT_RELAUNCH_AFTER, true)
        );
        assert_eq!(
            hello_wait_slice(t1 + AGENT_RELAUNCH_AFTER, deadline, MAX_AGENT_LAUNCHES),
            (deadline, false)
        );
        // A timeout shorter than the relaunch delay: one launch only.
        let short = t0 + Duration::from_secs(10);
        assert_eq!(hello_wait_slice(t0, short, 1), (short, false));
        // Never a relaunch whose wait would end at or past the deadline.
        let tight = t0 + AGENT_RELAUNCH_AFTER;
        assert_eq!(hello_wait_slice(t0, tight, 1), (tight, false));
    }

    #[test]
    fn hello_wait_resumes_after_a_timed_out_wait() {
        let root = std::env::temp_dir().join(format!("wsbb-hello-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut st = state(&root, 1);
        let l = st.layout();
        fs::create_dir_all(l.tx_dir()).unwrap();
        fs::create_dir_all(l.rx_dir()).unwrap();
        let cap = st.max_file_size;
        st.tx_id = crate::transport::create_transport_file(&l.tx_file(), H2G_FORMAT, cap).unwrap();
        st.rx_id = crate::transport::create_transport_file(&l.rx_file(), G2H_FORMAT, cap).unwrap();
        fs::write(l.lock_file(), [0u8; 16]).unwrap();

        let mut frames = hello_reader(&st, ChannelKind::Exec).unwrap();
        // Nothing written yet: the wait times out, no error.
        let soon = Instant::now() + Duration::from_millis(200);
        assert_eq!(read_hello(&mut frames, soon).unwrap(), None);

        // A later launch answers: the same reader gets the Hello.
        let hello = Hello {
            min_version: MIN_SUPPORTED_VERSION,
            max_version: MAX_SUPPORTED_VERSION,
            selected_version: MAX_SUPPORTED_VERSION,
            pid: 42,
            max_payload: 1024,
            info: format!("agent;build={}", crate::BUILD_ID),
        };
        let mut w = FileWriter::open(&l.rx_file(), G2H_FORMAT, cap, false, false, None).unwrap();
        write_frame(
            &mut w,
            &Frame::new(MessageType::Hello, SESSION_STREAM, hello.encode()),
            1024,
        )
        .unwrap();
        let later = Instant::now() + Duration::from_secs(5);
        let got = read_hello(&mut frames, later).unwrap().unwrap();
        assert_eq!(got.pid, 42);
        drop((frames, w));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn log_tail_is_bounded_and_never_follows_a_junction() {
        let root = std::env::temp_dir().join(format!("wsbb-tail-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("target")).unwrap();
        let log = root.join("agent.log");
        fs::write(&log, b"0123456789").unwrap();
        assert_eq!(read_log_tail(&log, 4).unwrap(), (b"6789".to_vec(), 10));
        assert_eq!(
            read_log_tail(&log, 64).unwrap(),
            (b"0123456789".to_vec(), 10)
        );
        let missing = read_log_tail(&root.join("none.log"), 64).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        // A folder, or a junction the sandbox put in place of the log.
        assert!(read_log_tail(&root.join("target"), 64).is_err());
        fs::write(root.join("target").join("secret"), b"host data").unwrap();
        let link = root.join("link.log");
        let made = Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&link)
            .arg(root.join("target"))
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(made.success());
        assert!(read_log_tail(&link, 64).is_err());
        assert!(!is_plain_dir(&link));
        fs::remove_dir(&link).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn failed_start_keeps_its_logs_and_only_the_last_ones() {
        let home = std::env::temp_dir().join(format!("wsbb-failed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        let mut st = state(&home.join("sessions").join("s-2000000000-1-0"), 1);
        st.mode = SessionMode::Wsb;
        st.sandbox_id = "e8aa91d4-9a58-4fc6-8bf4-c8c7e922b302".into();
        let l = st.layout();
        fs::create_dir_all(l.rx_dir()).unwrap();
        fs::write(l.agent_log(), b"agent starting\n").unwrap();
        // Older failed starts, over the limit.
        let kept_dir = home.join(FAILED_STARTS_DIR);
        for i in 0..MAX_FAILED_STARTS + 2 {
            fs::create_dir_all(kept_dir.join(format!("s-{}-1-0", 1_000_000_000 + i))).unwrap();
        }

        let launches = vec!["launch 1: wsb exec succeeded after 1 run(s), no output".to_string()];
        let dest = keep_start_logs(
            &home,
            &st,
            StartOutcome::Failed("agent did not answer\x1b[2J"),
            &launches,
        )
        .unwrap();
        assert_eq!(dest, kept_dir.join("s-2000000000-1-0"));
        let report = fs::read_to_string(dest.join("start.txt")).unwrap();
        assert!(
            report.contains("error: agent did not answer^[[2J"),
            "{report}"
        );
        assert!(report.contains("sandbox id: e8aa91d4-9a58-4fc6-8bf4-c8c7e922b302"));
        assert!(report.contains("launch 1: wsb exec succeeded after 1 run(s)"));
        assert!(
            report.contains("agent.log: last 15 of 15 bytes kept"),
            "{report}"
        );
        assert!(!report.contains("desktop.log"));
        assert_eq!(
            fs::read(dest.join("agent.log")).unwrap(),
            b"agent starting\n"
        );

        let left: Vec<String> = fs::read_dir(&kept_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left.len(), MAX_FAILED_STARTS);
        assert!(!left.contains(&"s-1000000000-1-0".to_string()));
        assert!(left.contains(&"s-1000000011-1-0".to_string()));

        // No log at all: the agent never wrote one.
        let mut st2 = state(&home.join("sessions").join("s-2000000001-1-0"), 1);
        st2.mode = SessionMode::Wsb;
        let dest2 = keep_start_logs(&home, &st2, StartOutcome::Failed("x"), &[]).unwrap();
        let report2 = fs::read_to_string(dest2.join("start.txt")).unwrap();
        assert!(report2.contains("agent.log: absent"), "{report2}");
        assert!(report2.contains("sandbox id: -"));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn launch_line_tells_whether_the_guest_saw_the_tx_file() {
        let out = |stdout: &str| sandbox::ExecOutput {
            attempts: 1,
            stdout: stdout.into(),
        };
        assert_eq!(
            launch_line(1, None, &out("{\r\n  \"ExitCode\": 0\r\n}")),
            "launch 1: tx file visible, agent log written in the guest; wsb exec succeeded after 1 run(s), output: { \"ExitCode\": 0 }"
        );
        assert!(
            launch_line(
                2,
                Some(Duration::from_millis(20_600)),
                &out("{\"ExitCode\": 3}")
            )
            .starts_with("launch 2 at 20.6s: tx file NOT visible in the guest; ")
        );
        assert!(
            launch_line(1, None, &out("{\"ExitCode\": 4}"))
                .starts_with("launch 1: tx file visible, agent log NOT written in the guest; ")
        );
        assert!(launch_line(1, None, &out("")).starts_with("launch 1: unknown in the guest; "));
        assert_eq!(guest_tx_file(), r"C:\bridge\tx\stream.bin");
        assert_eq!(guest_agent_log(), r"C:\bridge\rx\agent.log");
    }

    #[test]
    fn relaunched_start_keeps_its_logs() {
        let home = std::env::temp_dir().join(format!("wsbb-relaunched-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        let mut st = state(&home.join("sessions").join("s-2000000002-1-0"), 1);
        st.mode = SessionMode::Wsb;
        st.sandbox_id = "e8aa91d4-9a58-4fc6-8bf4-c8c7e922b302".into();
        let l = st.layout();
        fs::create_dir_all(l.rx_dir()).unwrap();
        // The second agent appends to the log of the first one.
        fs::write(
            l.agent_log(),
            b"agent[10]: agent starting\nagent[20]: agent starting\nagent[20]: handshake done\n",
        )
        .unwrap();
        let launches = vec![
            "launch 1: wsb exec succeeded after 1 run(s), no output".to_string(),
            "launch 2 at 20.4s: wsb exec succeeded after 1 run(s), no output".to_string(),
        ];
        let dest = keep_start_logs(&home, &st, StartOutcome::Relaunched, &launches).unwrap();
        assert_eq!(dest, home.join(FAILED_STARTS_DIR).join("s-2000000002-1-0"));
        let report = fs::read_to_string(dest.join("start.txt")).unwrap();
        assert!(
            report.contains("outcome: the agent answered after 2 launches"),
            "{report}"
        );
        assert!(!report.contains("error:"));
        assert!(report.contains("launch 2 at 20.4s"));
        assert!(
            fs::read_to_string(dest.join("agent.log"))
                .unwrap()
                .contains("agent[10]: agent starting")
        );
        // The session itself is left as it is.
        assert!(l.agent_log().exists());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn sanitizes_escape_sequences() {
        let mut out = Vec::new();
        sanitize_terminal(b"ok\x1b[2J\r\n\x07\tz\x7f\xc2\x9bx\xc3\xa9", &mut out);
        assert_eq!(out, b"ok^[[2J\r\n^G\tz^?^?x\xc3\xa9");
    }

    fn state(root: &Path, created: u64) -> SessionState {
        let id = FileIdentity {
            volume_serial: 1,
            file_index: 2,
        };
        SessionState {
            mode: SessionMode::Local,
            sandbox_id: String::new(),
            root: root.to_path_buf(),
            tx_id: id,
            rx_id: id,
            max_file_size: 65536,
            max_payload: 1024,
            agent_pid: 0,
            agent_info: String::new(),
            created,
            sandbox: SandboxOptions::default(),
            desktop: None,
            guard: None,
        }
    }

    #[test]
    fn new_client_follows_a_rotation_others_left_unread() {
        let root = std::env::temp_dir().join(format!("wsbb-skip-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut st = state(&root, 1);
        let l = st.layout();
        fs::create_dir_all(l.tx_dir()).unwrap();
        fs::create_dir_all(l.rx_dir()).unwrap();
        let cap = st.max_file_size;
        st.tx_id = crate::transport::create_transport_file(&l.tx_file(), H2G_FORMAT, cap).unwrap();
        st.rx_id = crate::transport::create_transport_file(&l.rx_file(), G2H_FORMAT, cap).unwrap();
        fs::write(l.lock_file(), [0u8; 16]).unwrap();
        let agent_write = |path: &Path, f: &Frame| {
            let mut w = FileWriter::open(path, G2H_FORMAT, cap, false, false, None).unwrap();
            write_frame(&mut w, f, 1024).unwrap();
        };
        let out = |sid: u32| Frame::new(MessageType::Stdout, sid, vec![b'x'; 10]);

        // A client reads its last frame, then the host starts segment 1.
        let mut a = HostChannel::open(st.clone(), PollConfig::default()).unwrap();
        agent_write(&l.rx_file(), &out(5));
        let deadline = Some(Instant::now() + Duration::from_secs(5));
        assert_eq!(a.frames.read_frame(deadline, None).unwrap(), out(5));
        a.save_checkpoint();
        drop(a);
        let files = channel_files(&st, ChannelKind::Exec).unwrap();
        let lock = open_lock(&files).unwrap();
        assert_eq!(
            rotate_locked(&mut LockGuard::new(&lock).unwrap(), &files, 1024).unwrap(),
            1
        );
        // The agent leaves segment 0 after that client is gone.
        let rot = Frame::new(
            MessageType::Rotate,
            SESSION_STREAM,
            Rotate { segment: 1 }.encode(),
        );
        agent_write(&l.rx_file(), &rot);
        agent_write(&segment_path(&l.rx_file(), 1), &out(6));

        // The next client starts at the checkpoint, follows the rotation
        // and deletes segment 0.
        let mut b = HostChannel::open(st.clone(), PollConfig::default()).unwrap();
        assert_eq!(b.frames.segment(), 0);
        assert_eq!(b.frames.read_frame(deadline, None).unwrap(), out(6));
        assert_eq!(b.frames.segment(), 1);
        assert!(!l.tx_file().exists() && !l.rx_file().exists());
        drop(b);
        // Later clients open segment 1 directly.
        let c = HostChannel::open(st.clone(), PollConfig::default()).unwrap();
        assert_eq!(c.frames.segment(), 1);
        drop(c);
        drop(lock);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn late_teardown_keeps_a_newer_session_state() {
        let home = std::env::temp_dir().join(format!("wsbb-state-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        let old = state(&home.join("sessions").join("s-old"), 1);
        let new = state(&home.join("sessions").join("s-new"), 2);
        // A newer session was published: the old one must not remove it.
        new.save(&home).unwrap();
        assert!(!SessionState::remove_if_current(&home, &old));
        let kept = SessionState::load(&home).unwrap().unwrap();
        assert_eq!((kept.root, kept.created), (new.root.clone(), 2));
        // Same root, other creation time: still another session.
        assert!(!SessionState::remove_if_current(
            &home,
            &state(&new.root, 3)
        ));
        assert!(SessionState::remove_if_current(&home, &new));
        assert!(SessionState::load(&home).unwrap().is_none());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn lifecycle_lock_is_exclusive_and_survives_a_dead_holder() {
        let home = std::env::temp_dir().join(format!("wsbb-lock-{}", std::process::id()));
        let held = lifecycle_lock(&home, Duration::ZERO).unwrap().unwrap();
        let h2 = home.clone();
        let other = std::thread::spawn(move || {
            lifecycle_lock(&h2, Duration::from_millis(50))
                .unwrap()
                .is_some()
        });
        assert!(!other.join().unwrap(), "acquired while held");
        drop(held);
        // A holder thread that ends without releasing abandons the mutex:
        // the next caller still gets it.
        let h3 = home.clone();
        std::thread::spawn(move || std::mem::forget(lifecycle_lock(&h3, Duration::ZERO)))
            .join()
            .unwrap();
        assert!(
            lifecycle_lock(&home, Duration::from_secs(5))
                .unwrap()
                .is_some()
        );
        // Homes differing only in case share the lock name.
        assert_eq!(
            lifecycle_mutex_name(Path::new(r"C:\Users\X\.wsb-bridge")),
            lifecycle_mutex_name(Path::new(r"c:\users\x\.WSB-BRIDGE"))
        );
    }

    #[test]
    fn identity_round_trip() {
        let i = FileIdentity {
            volume_serial: 0xdeadbeef,
            file_index: 0x0123456789abcdef,
        };
        assert_eq!(parse_id(&fmt_id(i)), Some(i));
    }
}
