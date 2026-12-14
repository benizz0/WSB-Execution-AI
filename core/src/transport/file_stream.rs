//! Byte stream over a file shared through Windows Sandbox mapped folders.
//!
//! Phase-1 measurements (see `docs/benchmark.md`) drive the design:
//!
//! * guest -> host: a plain **append-only** file works. The guest appends,
//!   the host reads at an explicit offset with a persistent handle and sees
//!   new bytes within a few milliseconds.
//! * host -> guest: the guest **never** observes a host file growing
//!   (appended bytes stay invisible, even after reopening, even unbuffered),
//!   and buffered guest reads keep returning stale cached data after
//!   in-place host writes. Only in-place writes read by the guest with
//!   `FILE_FLAG_NO_BUFFERING` are reliably visible. This direction therefore
//!   uses a pre-allocated **log** file with a committed-length header:
//!
//! ```text
//! offset 0   magic "WSBL"            (4 bytes)
//! offset 4   format version = 1      (u32 LE)
//! offset 8   committed length N      (u64 LE)
//! offset 16  !N (bitwise not)        (u64 LE)  torn-read detection
//! offset 24  segment number          (u64 LE)  written once, at creation
//! offset 32  data[0 .. capacity]     (file pre-sized, sparse)
//! ```
//!
//! A session uses a sequence of file pairs ("segments", see
//! [`segment_path`]): when a pair fills up, the protocol moves to the next
//! one. The segment number of a log file lets the reader check that it
//! opened the file it was told to (it was 0, "reserved", in the first
//! format, which is the number of the first segment).
//!
//! In both formats the stream is append-only from the protocol's point of
//! view, and reaching the end of the available data is *not* a
//! disconnection: the reader waits (adaptive polling) for more data.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_NO_BUFFERING, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE,
};

use crate::win::{self, FileIdentity};

/// Default data capacity of one transport file (256 MiB).
pub const DEFAULT_MAX_FILE_SIZE: u64 = 256 * 1024 * 1024;
pub const LOG_MAGIC: [u8; 4] = *b"WSBL";
pub const LOG_VERSION: u32 = 1;
pub const LOG_HEADER: u64 = 32;

/// Alignment used for unbuffered reads (multiple of every sector size).
const ALIGN: usize = 4096;
/// Maximum unbuffered read per request.
const BOUNCE: usize = 256 * 1024;

const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

/// How often an idle reader checks that its file was not deleted/replaced.
const IDENTITY_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// On-disk format of a transport file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// Pre-allocated file + committed-length header, in-place writes.
    /// Used host -> guest.
    Log,
    /// Plain file, the writer appends. Used guest -> host.
    Append,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollConfig {
    /// Interval used right after data was received.
    pub min: Duration,
    /// Upper bound reached by exponential back-off while idle.
    pub max: Duration,
}

impl PollConfig {
    pub fn fixed(interval: Duration) -> Self {
        Self {
            min: interval,
            max: interval,
        }
    }

    pub fn adaptive(min: Duration, max: Duration) -> Self {
        Self {
            min,
            max: max.max(min),
        }
    }
}

impl Default for PollConfig {
    fn default() -> Self {
        Self::adaptive(Duration::from_millis(1), Duration::from_millis(20))
    }
}

#[derive(Debug)]
pub enum TransportError {
    Io(io::Error),
    TimedOut,
    Cancelled,
    /// The transport file capacity is exhausted.
    LimitReached {
        size: u64,
        limit: u64,
    },
    /// The transport file disappeared, was replaced, or is corrupt.
    Disconnected(String),
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::TimedOut => write!(f, "timed out"),
            Self::Cancelled => write!(f, "cancelled"),
            Self::LimitReached { size, limit } => {
                write!(
                    f,
                    "transport file size limit reached ({size} / {limit} bytes)"
                )
            }
            Self::Disconnected(why) => write!(f, "transport disconnected: {why}"),
        }
    }
}

impl std::error::Error for TransportError {}

impl From<io::Error> for TransportError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Open options shared by every transport file: never follow reparse points
/// (symlinks, junctions) and let the peer keep its own handle.
fn base_options(extra_flags: u32) -> OpenOptions {
    let mut o = OpenOptions::new();
    o.share_mode(SHARE_ALL)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | extra_flags);
    o
}

/// Check that an opened transport file is a plain file with the expected
/// identity (when known). Returns its identity.
pub fn verify_regular_file(
    file: &File,
    path: &Path,
    expected: Option<FileIdentity>,
) -> Result<FileIdentity, TransportError> {
    let info = win::file_info(file)?;
    if info.is_reparse_point() {
        return Err(TransportError::Disconnected(format!(
            "{} is a reparse point (symlink/junction), refusing to use it",
            path.display()
        )));
    }
    if !file.metadata()?.is_file() {
        return Err(TransportError::Disconnected(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if let Some(exp) = expected
        && exp != info.identity
    {
        return Err(TransportError::Disconnected(format!(
            "{} was replaced (file identity changed)",
            path.display()
        )));
    }
    Ok(info.identity)
}

fn encode_header(committed: u64, segment: u64) -> [u8; LOG_HEADER as usize] {
    let mut h = [0u8; LOG_HEADER as usize];
    h[0..4].copy_from_slice(&LOG_MAGIC);
    h[4..8].copy_from_slice(&LOG_VERSION.to_le_bytes());
    h[8..16].copy_from_slice(&committed.to_le_bytes());
    h[16..24].copy_from_slice(&(!committed).to_le_bytes());
    h[24..32].copy_from_slice(&segment.to_le_bytes());
    h
}

/// Path of the file of `segment` for a transport file whose first segment
/// is `base`: segment 0 is `base` itself, segment n of `dir\stream.bin` is
/// `dir\stream.n.bin`. Both ends derive the names from the number, so no
/// path ever travels in a frame.
pub fn segment_path(base: &Path, segment: u64) -> PathBuf {
    if segment == 0 {
        return base.to_path_buf();
    }
    let stem = base
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = match base.extension() {
        Some(ext) => format!("{stem}.{segment}.{}", ext.to_string_lossy()),
        None => format!("{stem}.{segment}"),
    };
    base.with_file_name(name)
}

/// Parse a log header: `Ok(None)` for a torn read (copies disagree).
fn parse_header(h: &[u8]) -> Result<Option<u64>, TransportError> {
    if h.len() < 24
        || h[0..4] != LOG_MAGIC
        || u32::from_le_bytes(h[4..8].try_into().unwrap()) != LOG_VERSION
    {
        return Err(TransportError::Disconnected(
            "not a wsb-bridge transport log file".into(),
        ));
    }
    let n = u64::from_le_bytes(h[8..16].try_into().unwrap());
    let check = u64::from_le_bytes(h[16..24].try_into().unwrap());
    Ok((check == !n).then_some(n))
}

fn read_full_at(file: &File, buf: &mut [u8], mut offset: u64) -> io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        let n = file.seek_read(&mut buf[done..], offset)?;
        if n == 0 {
            break;
        }
        done += n;
        offset += n as u64;
    }
    Ok(done)
}

fn write_full_at(file: &File, buf: &[u8], mut offset: u64) -> io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        let n = file.seek_write(&buf[done..], offset)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "short write"));
        }
        done += n;
        offset += n as u64;
    }
    Ok(())
}

/// Create a new transport file (fails if it already exists). A `Log` file is
/// made sparse when possible and pre-sized to `capacity` data bytes.
pub fn create_transport_file(
    path: &Path,
    format: Format,
    capacity: u64,
) -> Result<FileIdentity, TransportError> {
    create_segment_file(path, format, capacity, 0)
}

/// [`create_transport_file`] for the file of `segment`: a `Log` file
/// records the number in its header (an `Append` file has no header).
pub fn create_segment_file(
    path: &Path,
    format: Format,
    capacity: u64,
    segment: u64,
) -> Result<FileIdentity, TransportError> {
    let f = base_options(0)
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)?;
    let id = verify_regular_file(&f, path, None)?;
    if format == Format::Log {
        let _ = win::set_sparse(&f);
        write_full_at(&f, &encode_header(0, segment), 0)?;
        f.set_len(LOG_HEADER + capacity)?;
    }
    Ok(id)
}

/// Reading end of a transport file.
pub struct FileReader {
    file: File,
    path: PathBuf,
    format: Format,
    identity: FileIdentity,
    offset: u64,
    capacity: u64,
    poll: PollConfig,
    interval: Duration,
    last_identity_check: Instant,
    /// Aligned bounce buffer for FILE_FLAG_NO_BUFFERING reads.
    bounce: Option<Vec<u8>>,
}

impl FileReader {
    /// `capacity`: maximum number of data bytes accepted from this file.
    /// `unbuffered`: read with FILE_FLAG_NO_BUFFERING (mandatory for the
    /// guest reading host-written data, see module documentation).
    pub fn open(
        path: &Path,
        format: Format,
        poll: PollConfig,
        capacity: u64,
        unbuffered: bool,
        expected: Option<FileIdentity>,
    ) -> Result<Self, TransportError> {
        let flags = if unbuffered {
            FILE_FLAG_NO_BUFFERING
        } else {
            0
        };
        let file = base_options(flags).read(true).open(path)?;
        let identity = verify_regular_file(&file, path, expected)?;
        let mut r = Self {
            file,
            path: path.to_path_buf(),
            format,
            identity,
            offset: 0,
            capacity,
            poll,
            interval: poll.min,
            last_identity_check: Instant::now(),
            bounce: unbuffered.then(|| vec![0u8; BOUNCE + ALIGN]),
        };
        if format == Format::Log {
            r.committed()?;
        }
        Ok(r)
    }

    pub fn offset(&self) -> u64 {
        self.offset
    }

    pub fn identity(&self) -> FileIdentity {
        self.identity
    }

    /// Start reading at `offset` (must be a frame boundary for framed use).
    pub fn set_offset(&mut self, offset: u64) {
        self.offset = offset;
    }

    pub fn set_poll(&mut self, poll: PollConfig) {
        self.poll = poll;
        self.interval = poll.min;
    }

    /// Read at an absolute file offset, through the aligned bounce buffer
    /// when unbuffered. Returns fewer bytes than requested only at EOF.
    fn read_at(&mut self, dst: &mut [u8], offset: u64) -> io::Result<usize> {
        let Some(bounce) = self.bounce.as_mut() else {
            return read_full_at(&self.file, dst, offset);
        };
        let base = (ALIGN - bounce.as_ptr() as usize % ALIGN) % ALIGN;
        let mut done = 0;
        while done < dst.len() {
            let pos = offset + done as u64;
            let start = pos & !(ALIGN as u64 - 1);
            let skip = (pos - start) as usize;
            let need = skip + (dst.len() - done);
            let len = need.div_ceil(ALIGN).saturating_mul(ALIGN).min(BOUNCE);
            let n = self.file.seek_read(&mut bounce[base..base + len], start)?;
            if n <= skip {
                break;
            }
            let take = (n - skip).min(dst.len() - done);
            dst[done..done + take].copy_from_slice(&bounce[base + skip..base + skip + take]);
            done += take;
            if n < len {
                break;
            }
        }
        Ok(done)
    }

    /// Committed length of a `Log` file. `Ok(None)` on a torn header read.
    pub fn committed(&mut self) -> Result<Option<u64>, TransportError> {
        let mut h = [0u8; 24];
        if self.read_at(&mut h, 0)? != 24 {
            return Err(TransportError::Disconnected(
                "transport header truncated".into(),
            ));
        }
        parse_header(&h)
    }

    /// Segment number recorded in the header of a `Log` file.
    pub fn segment(&mut self) -> Result<u64, TransportError> {
        if self.format != Format::Log {
            return Err(TransportError::Disconnected(
                "an append transport file has no segment number".into(),
            ));
        }
        let mut h = [0u8; LOG_HEADER as usize];
        if self.read_at(&mut h, 0)? != h.len() {
            return Err(TransportError::Disconnected(
                "transport header truncated".into(),
            ));
        }
        parse_header(&h)?;
        Ok(u64::from_le_bytes(h[24..32].try_into().unwrap()))
    }

    /// Current length of the file (`Append`: bytes written by the peer so
    /// far). Read through the open handle: the path is not looked up again.
    pub fn file_len(&self) -> Result<u64, TransportError> {
        Ok(self.file.metadata()?.len())
    }

    /// Single non-blocking read attempt at the current offset.
    /// Returns `Ok(0)` when no new data is available yet.
    pub fn try_read(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
        match self.format {
            Format::Log => {
                let Some(committed) = self.committed()? else {
                    return Ok(0); // torn header read, retry on next poll
                };
                if committed > self.capacity {
                    return Err(TransportError::Disconnected(format!(
                        "committed length {committed} exceeds capacity {}",
                        self.capacity
                    )));
                }
                if committed < self.offset {
                    return Err(TransportError::Disconnected(
                        "committed length went backwards".into(),
                    ));
                }
                if committed == self.offset {
                    if self.offset == self.capacity {
                        return Err(self.limit());
                    }
                    return Ok(0);
                }
                let want = (committed - self.offset).min(buf.len() as u64) as usize;
                let n = self.read_at(&mut buf[..want], LOG_HEADER + self.offset)?;
                if n < want {
                    return Err(TransportError::Disconnected(
                        "transport file truncated".into(),
                    ));
                }
                self.offset += n as u64;
                Ok(n)
            }
            Format::Append => {
                if self.offset >= self.capacity {
                    // Never read (and never buffer) beyond the agreed limit,
                    // whatever the peer wrote.
                    return Err(self.limit());
                }
                let want = (self.capacity - self.offset).min(buf.len() as u64) as usize;
                let n = self.read_at(&mut buf[..want], self.offset)?;
                self.offset += n as u64;
                Ok(n)
            }
        }
    }

    fn limit(&self) -> TransportError {
        TransportError::LimitReached {
            size: self.offset,
            limit: self.capacity,
        }
    }

    /// Blocking read: waits until at least one byte is available, the
    /// deadline expires or `cancel` is set. Uses adaptive polling.
    pub fn read(
        &mut self,
        buf: &mut [u8],
        deadline: Option<Instant>,
        cancel: Option<&AtomicBool>,
    ) -> Result<usize, TransportError> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(TransportError::Cancelled);
            }
            let n = self.try_read(buf)?;
            if n > 0 {
                self.interval = self.poll.min;
                return Ok(n);
            }
            let now = Instant::now();
            if now.duration_since(self.last_identity_check) >= IDENTITY_CHECK_INTERVAL {
                self.last_identity_check = now;
                self.check_path()?;
            }
            let mut sleep = self.interval;
            if let Some(d) = deadline {
                if now >= d {
                    return Err(TransportError::TimedOut);
                }
                sleep = sleep.min(d - now);
            }
            std::thread::sleep(sleep);
            self.interval = (self.interval * 2).min(self.poll.max);
        }
    }

    /// Fill `buf` completely (handles partial reads).
    pub fn read_exact(
        &mut self,
        buf: &mut [u8],
        deadline: Option<Instant>,
        cancel: Option<&AtomicBool>,
    ) -> Result<(), TransportError> {
        let mut done = 0;
        while done < buf.len() {
            done += self.read(&mut buf[done..], deadline, cancel)?;
        }
        Ok(())
    }

    /// Detect deletion or replacement of the file behind our handle.
    fn check_path(&mut self) -> Result<(), TransportError> {
        match base_options(0).read(true).open(&self.path) {
            Ok(f) => verify_regular_file(&f, &self.path, Some(self.identity)).map(|_| ()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(TransportError::Disconnected(
                format!("{} was deleted", self.path.display()),
            )),
            // Delete-pending files report access denied: treat as deleted.
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Err(
                TransportError::Disconnected(format!("{} is being deleted", self.path.display())),
            ),
            Err(e) => Err(TransportError::Io(e)),
        }
    }
}

/// Writing end of a transport file.
pub struct FileWriter {
    file: File,
    format: Format,
    capacity: u64,
    committed: u64,
    /// `Log` only: several processes write this file (host side, serialized
    /// by an external lock), re-read the committed length before writing.
    shared: bool,
    flush_each_write: bool,
}

impl FileWriter {
    pub fn open(
        path: &Path,
        format: Format,
        capacity: u64,
        flush_each_write: bool,
        shared: bool,
        expected: Option<FileIdentity>,
    ) -> Result<Self, TransportError> {
        let file = match format {
            // append(true) => FILE_APPEND_DATA without FILE_WRITE_DATA: every
            // WriteFile lands at the current end of file.
            Format::Append => base_options(0).append(true).open(path)?,
            Format::Log => base_options(0).read(true).write(true).open(path)?,
        };
        verify_regular_file(&file, path, expected)?;
        let committed = match format {
            Format::Append => file.metadata()?.len(),
            Format::Log => {
                let mut h = [0u8; 24];
                if read_full_at(&file, &mut h, 0)? != 24 {
                    return Err(TransportError::Disconnected(
                        "transport header truncated".into(),
                    ));
                }
                parse_header(&h)?.ok_or_else(|| {
                    TransportError::Disconnected("corrupt transport header".into())
                })?
            }
        };
        if committed > capacity {
            return Err(TransportError::LimitReached {
                size: committed,
                limit: capacity,
            });
        }
        Ok(Self {
            file,
            format,
            capacity,
            committed,
            shared,
            flush_each_write,
        })
    }

    /// Bytes written so far (as known by this writer).
    pub fn len(&self) -> u64 {
        self.committed
    }

    /// Bytes written so far by every writer: a shared `Log` file re-reads
    /// its committed length (call it under the external lock).
    pub fn refresh(&mut self) -> Result<u64, TransportError> {
        if self.shared && self.format == Format::Log {
            let mut h = [0u8; 24];
            read_full_at(&self.file, &mut h, 0)?;
            self.committed = parse_header(&h)?
                .ok_or_else(|| TransportError::Disconnected("corrupt transport header".into()))?;
        }
        Ok(self.committed)
    }

    /// Data capacity of the file.
    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    pub fn is_empty(&self) -> bool {
        self.committed == 0
    }

    /// Write `data` entirely after the current end of the stream.
    pub fn write_all(&mut self, data: &[u8]) -> Result<(), TransportError> {
        self.refresh()?;
        let end = self.committed.saturating_add(data.len() as u64);
        if end > self.capacity {
            return Err(TransportError::LimitReached {
                size: self.committed,
                limit: self.capacity,
            });
        }
        match self.format {
            Format::Append => {
                self.file.write_all(data)?;
                if self.flush_each_write {
                    self.file.sync_data()?;
                }
            }
            Format::Log => {
                write_full_at(&self.file, data, LOG_HEADER + self.committed)?;
                if self.flush_each_write {
                    self.file.sync_data()?;
                }
                // Publish: value and complement in a single 16-byte write,
                // after the data (same host cache, ordered).
                let h = encode_header(end, 0);
                write_full_at(&self.file, &h[8..24], 8)?;
            }
        }
        self.committed = end;
        Ok(())
    }
}
