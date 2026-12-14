//! Binary frame format. See `docs/protocol.md` for the normative description.
//!
//! Every field is encoded explicitly in little-endian order; no Rust structure
//! is ever transmuted to or from bytes.

use std::fmt;

pub const MAGIC: [u8; 4] = *b"WSBB";
/// Version written in every frame header once the session is established.
pub const PROTOCOL_VERSION: u8 = 1;
/// Range of protocol versions this build can speak (used by the handshake).
pub const MIN_SUPPORTED_VERSION: u8 = 1;
pub const MAX_SUPPORTED_VERSION: u8 = 1;
pub const HEADER_LEN: usize = 16;
/// Default maximum payload length of a single frame (1 MiB).
pub const DEFAULT_MAX_PAYLOAD: u32 = 1024 * 1024;
/// Upper bound accepted for a configured maximum payload (16 MiB).
pub const ABSOLUTE_MAX_PAYLOAD: u32 = 16 * 1024 * 1024;
/// Stream used for session-level messages (Hello, Shutdown).
pub const SESSION_STREAM: u32 = 0;

/// Limits applied when decoding an `Exec` payload.
pub const MAX_EXEC_ARGS: usize = 1024;
pub const MAX_EXEC_STRING: usize = 32 * 1024;
pub const MAX_HELLO_INFO: usize = 4096;
pub const MAX_ERROR_MESSAGE: usize = 4096;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MessageType {
    Hello = 0x01,
    Heartbeat = 0x02,
    /// Session stream, both directions: switch to the next transport
    /// segment (see [`Rotate`]).
    Rotate = 0x03,
    /// Session stream, agent -> host: please start the next segment.
    RotateRequest = 0x04,

    Exec = 0x10,
    Stdin = 0x11,
    Stdout = 0x12,
    Stderr = 0x13,
    Exit = 0x14,
    Kill = 0x15,
    StdinEof = 0x16,

    DesktopRequest = 0x20,
    DesktopData = 0x21,
    DesktopResult = 0x22,

    Shutdown = 0x30,

    Error = 0xFF,
}

impl MessageType {
    pub fn from_u8(value: u8) -> Option<Self> {
        Some(match value {
            0x01 => Self::Hello,
            0x02 => Self::Heartbeat,
            0x03 => Self::Rotate,
            0x04 => Self::RotateRequest,
            0x10 => Self::Exec,
            0x11 => Self::Stdin,
            0x12 => Self::Stdout,
            0x13 => Self::Stderr,
            0x14 => Self::Exit,
            0x15 => Self::Kill,
            0x16 => Self::StdinEof,
            0x20 => Self::DesktopRequest,
            0x21 => Self::DesktopData,
            0x22 => Self::DesktopResult,
            0x30 => Self::Shutdown,
            0xFF => Self::Error,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    BadMagic([u8; 4]),
    UnsupportedVersion(u8),
    UnknownMessageType(u8),
    ReservedFlags(u16),
    PayloadTooLarge { len: u64, max: u32 },
    InvalidPayload(&'static str),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadMagic(m) => write!(f, "bad frame magic {m:02x?}"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported frame version {v}"),
            Self::UnknownMessageType(t) => write!(f, "unknown message type 0x{t:02x}"),
            Self::ReservedFlags(fl) => write!(f, "reserved flags set: 0x{fl:04x}"),
            Self::PayloadTooLarge { len, max } => {
                write!(f, "payload length {len} exceeds maximum {max}")
            }
            Self::InvalidPayload(why) => write!(f, "invalid payload: {why}"),
        }
    }
}

impl std::error::Error for FrameError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub version: u8,
    pub msg_type: MessageType,
    pub flags: u16,
    pub stream_id: u32,
    pub payload_len: u32,
}

impl Header {
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        b[0..4].copy_from_slice(&MAGIC);
        b[4] = self.version;
        b[5] = self.msg_type as u8;
        b[6..8].copy_from_slice(&self.flags.to_le_bytes());
        b[8..12].copy_from_slice(&self.stream_id.to_le_bytes());
        b[12..16].copy_from_slice(&self.payload_len.to_le_bytes());
        b
    }

    /// Decode and validate a header. The payload length is checked against
    /// `max_payload` before anything is allocated for it.
    pub fn decode(b: &[u8; HEADER_LEN], max_payload: u32) -> Result<Self, FrameError> {
        let magic = [b[0], b[1], b[2], b[3]];
        if magic != MAGIC {
            return Err(FrameError::BadMagic(magic));
        }
        let version = b[4];
        if version != PROTOCOL_VERSION {
            return Err(FrameError::UnsupportedVersion(version));
        }
        let msg_type = MessageType::from_u8(b[5]).ok_or(FrameError::UnknownMessageType(b[5]))?;
        let flags = u16::from_le_bytes([b[6], b[7]]);
        if flags != 0 {
            return Err(FrameError::ReservedFlags(flags));
        }
        let stream_id = u32::from_le_bytes([b[8], b[9], b[10], b[11]]);
        let payload_len = u32::from_le_bytes([b[12], b[13], b[14], b[15]]);
        if payload_len > max_payload {
            return Err(FrameError::PayloadTooLarge {
                len: payload_len as u64,
                max: max_payload,
            });
        }
        Ok(Self {
            version,
            msg_type,
            flags,
            stream_id,
            payload_len,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub msg_type: MessageType,
    pub stream_id: u32,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn new(msg_type: MessageType, stream_id: u32, payload: Vec<u8>) -> Self {
        Self {
            msg_type,
            stream_id,
            payload,
        }
    }

    pub fn empty(msg_type: MessageType, stream_id: u32) -> Self {
        Self::new(msg_type, stream_id, Vec::new())
    }

    /// Serialize header + payload into one buffer so that it can be appended
    /// with a single write call.
    pub fn encode(&self, max_payload: u32) -> Result<Vec<u8>, FrameError> {
        let len = self.payload.len() as u64;
        if len > max_payload as u64 {
            return Err(FrameError::PayloadTooLarge {
                len,
                max: max_payload,
            });
        }
        let header = Header {
            version: PROTOCOL_VERSION,
            msg_type: self.msg_type,
            flags: 0,
            stream_id: self.stream_id,
            payload_len: len as u32,
        };
        let mut out = Vec::with_capacity(HEADER_LEN + self.payload.len());
        out.extend_from_slice(&header.encode());
        out.extend_from_slice(&self.payload);
        Ok(out)
    }

    /// Try to decode one frame from the start of `buf`.
    ///
    /// Returns `Ok(None)` when `buf` holds an incomplete (but so far valid)
    /// frame, `Ok(Some((frame, consumed)))` when a full frame is available.
    pub fn try_decode(buf: &[u8], max_payload: u32) -> Result<Option<(Frame, usize)>, FrameError> {
        if buf.len() < HEADER_LEN {
            // Validate what we already have of the magic to fail fast.
            let n = buf.len().min(4);
            if buf[..n] != MAGIC[..n] {
                let mut m = [0u8; 4];
                m[..n].copy_from_slice(&buf[..n]);
                return Err(FrameError::BadMagic(m));
            }
            return Ok(None);
        }
        let mut hb = [0u8; HEADER_LEN];
        hb.copy_from_slice(&buf[..HEADER_LEN]);
        let header = Header::decode(&hb, max_payload)?;
        let total = HEADER_LEN + header.payload_len as usize;
        if buf.len() < total {
            return Ok(None);
        }
        let frame = Frame::new(
            header.msg_type,
            header.stream_id,
            buf[HEADER_LEN..total].to_vec(),
        );
        Ok(Some((frame, total)))
    }
}

// ---------------------------------------------------------------------------
// Payload helpers
// ---------------------------------------------------------------------------

/// Bounds-checked little-endian reader over a payload.
pub struct PayloadReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> PayloadReader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub fn bytes(&mut self, n: usize) -> Result<&'a [u8], FrameError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or(FrameError::InvalidPayload("length overflow"))?;
        if end > self.buf.len() {
            return Err(FrameError::InvalidPayload("truncated payload"));
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    pub fn u8(&mut self) -> Result<u8, FrameError> {
        Ok(self.bytes(1)?[0])
    }

    pub fn u16(&mut self) -> Result<u16, FrameError> {
        let b = self.bytes(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    pub fn u32(&mut self) -> Result<u32, FrameError> {
        let b = self.bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn u64(&mut self) -> Result<u64, FrameError> {
        let b = self.bytes(8)?;
        Ok(u64::from_le_bytes(b.try_into().unwrap()))
    }

    pub fn i32(&mut self) -> Result<i32, FrameError> {
        Ok(self.u32()? as i32)
    }

    /// u32 length-prefixed UTF-8 string, bounded by `max` bytes, no NUL.
    pub fn string(&mut self, max: usize) -> Result<String, FrameError> {
        let len = self.u32()? as usize;
        if len > max {
            return Err(FrameError::InvalidPayload("string too long"));
        }
        let b = self.bytes(len)?;
        let s = std::str::from_utf8(b).map_err(|_| FrameError::InvalidPayload("invalid UTF-8"))?;
        if s.contains('\0') {
            return Err(FrameError::InvalidPayload("NUL character in string"));
        }
        Ok(s.to_owned())
    }

    pub fn rest(&mut self) -> &'a [u8] {
        let s = &self.buf[self.pos..];
        self.pos = self.buf.len();
        s
    }

    pub fn finish(&self) -> Result<(), FrameError> {
        if self.pos != self.buf.len() {
            return Err(FrameError::InvalidPayload("trailing bytes"));
        }
        Ok(())
    }
}

pub(crate) fn put_string(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

/// `Hello` payload (both directions).
///
/// Host -> agent: `selected_version` = 0, advertises the host's range.
/// Agent -> host: `selected_version` = negotiated version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    pub min_version: u8,
    pub max_version: u8,
    pub selected_version: u8,
    pub pid: u32,
    pub max_payload: u32,
    pub info: String,
}

impl Hello {
    pub fn encode(&self) -> Vec<u8> {
        let info = truncate_utf8(&self.info, MAX_HELLO_INFO);
        let mut out = Vec::with_capacity(12 + info.len());
        out.push(self.min_version);
        out.push(self.max_version);
        out.push(self.selected_version);
        out.push(0); // reserved
        out.extend_from_slice(&self.pid.to_le_bytes());
        out.extend_from_slice(&self.max_payload.to_le_bytes());
        out.extend_from_slice(info.as_bytes());
        out
    }

    pub fn decode(p: &[u8]) -> Result<Self, FrameError> {
        let mut r = PayloadReader::new(p);
        let min_version = r.u8()?;
        let max_version = r.u8()?;
        let selected_version = r.u8()?;
        let _reserved = r.u8()?;
        let pid = r.u32()?;
        let max_payload = r.u32()?;
        let info = r.rest();
        if info.len() > MAX_HELLO_INFO {
            return Err(FrameError::InvalidPayload("hello info too long"));
        }
        if min_version > max_version {
            return Err(FrameError::InvalidPayload(
                "hello: min_version > max_version",
            ));
        }
        Ok(Self {
            min_version,
            max_version,
            selected_version,
            pid,
            max_payload,
            info: String::from_utf8_lossy(info).into_owned(),
        })
    }
}

/// Negotiate the highest version supported by both sides.
pub fn negotiate_version(peer_min: u8, peer_max: u8) -> Option<u8> {
    let lo = peer_min.max(MIN_SUPPORTED_VERSION);
    let hi = peer_max.min(MAX_SUPPORTED_VERSION);
    (lo <= hi).then_some(hi)
}

/// Payload of `Rotate` and `RotateRequest`: the number of the segment to
/// switch to. Segments are numbered from 0 (the files created by `start`)
/// and each rotation moves to the next number, never back.
///
/// * host -> agent `Rotate(n)`: last frame of the host-to-guest file of
///   segment n-1; the next frames are in the files of segment n.
/// * agent -> host `Rotate(n)`: last frame of the guest-to-host file of
///   segment n-1, written once the agent has switched.
/// * agent -> host `RotateRequest(n)`: the guest-to-host file of segment
///   n-1 is half full; the host may ignore a request it has already served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rotate {
    pub segment: u64,
}

impl Rotate {
    pub fn encode(&self) -> Vec<u8> {
        self.segment.to_le_bytes().to_vec()
    }

    pub fn decode(p: &[u8]) -> Result<Self, FrameError> {
        let mut r = PayloadReader::new(p);
        let segment = r.u64()?;
        r.finish()?;
        if segment == 0 {
            return Err(FrameError::InvalidPayload("rotation to segment 0"));
        }
        Ok(Self { segment })
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecMode {
    /// `cmd.exe /d /s /c "<command>"`
    Cmd = 0,
    /// `powershell.exe -NoProfile -NonInteractive -EncodedCommand <command>`
    PowerShell = 1,
    /// Program + arguments, no interpreter.
    Direct = 2,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecRequest {
    pub mode: ExecMode,
    /// 0 = no timeout.
    pub timeout_ms: u32,
    pub cwd: Option<String>,
    /// Shell modes: exactly one element (the command line).
    /// Direct mode: program followed by its arguments.
    pub args: Vec<String>,
}

impl ExecRequest {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(self.mode as u8);
        out.push(0); // reserved
        out.extend_from_slice(&(self.args.len() as u16).to_le_bytes());
        out.extend_from_slice(&self.timeout_ms.to_le_bytes());
        put_string(&mut out, self.cwd.as_deref().unwrap_or(""));
        for a in &self.args {
            put_string(&mut out, a);
        }
        out
    }

    pub fn decode(p: &[u8]) -> Result<Self, FrameError> {
        let mut r = PayloadReader::new(p);
        let mode = match r.u8()? {
            0 => ExecMode::Cmd,
            1 => ExecMode::PowerShell,
            2 => ExecMode::Direct,
            _ => return Err(FrameError::InvalidPayload("unknown exec mode")),
        };
        if r.u8()? != 0 {
            return Err(FrameError::InvalidPayload("exec reserved byte set"));
        }
        let argc = r.u16()? as usize;
        if argc == 0 || argc > MAX_EXEC_ARGS {
            return Err(FrameError::InvalidPayload("bad argument count"));
        }
        if mode != ExecMode::Direct && argc != 1 {
            return Err(FrameError::InvalidPayload("shell mode expects one command"));
        }
        let timeout_ms = r.u32()?;
        let cwd = r.string(MAX_EXEC_STRING)?;
        let mut args = Vec::with_capacity(argc);
        for _ in 0..argc {
            args.push(r.string(MAX_EXEC_STRING)?);
        }
        r.finish()?;
        if args[0].is_empty() {
            return Err(FrameError::InvalidPayload("empty command"));
        }
        Ok(Self {
            mode,
            timeout_ms,
            cwd: (!cwd.is_empty()).then_some(cwd),
            args,
        })
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    Exited = 0,
    TimedOut = 1,
    Killed = 2,
    SpawnFailed = 3,
    ClientLost = 4,
    AgentShutdown = 5,
}

impl ExitReason {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Exited,
            1 => Self::TimedOut,
            2 => Self::Killed,
            3 => Self::SpawnFailed,
            4 => Self::ClientLost,
            5 => Self::AgentShutdown,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitStatus {
    pub code: i32,
    pub reason: ExitReason,
}

impl ExitStatus {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(5);
        out.extend_from_slice(&self.code.to_le_bytes());
        out.push(self.reason as u8);
        out
    }

    pub fn decode(p: &[u8]) -> Result<Self, FrameError> {
        let mut r = PayloadReader::new(p);
        let code = r.i32()?;
        let reason = ExitReason::from_u8(r.u8()?)
            .ok_or(FrameError::InvalidPayload("unknown exit reason"))?;
        r.finish()?;
        Ok(Self { code, reason })
    }
}

#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    Protocol = 1,
    LimitReached = 2,
    SpawnFailed = 3,
    UnknownStream = 4,
    VersionMismatch = 5,
    TransportLimit = 6,
    DuplicateStream = 7,
    StdinOverflow = 8,
    DesktopFailed = 9,
    RotationFailed = 10,
    Other = 0xFFFF,
}

impl ErrorCode {
    pub fn from_u16(v: u16) -> Self {
        match v {
            1 => Self::Protocol,
            2 => Self::LimitReached,
            3 => Self::SpawnFailed,
            4 => Self::UnknownStream,
            5 => Self::VersionMismatch,
            6 => Self::TransportLimit,
            7 => Self::DuplicateStream,
            8 => Self::StdinOverflow,
            9 => Self::DesktopFailed,
            10 => Self::RotationFailed,
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorPayload {
    pub code: ErrorCode,
    pub message: String,
}

impl ErrorPayload {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let msg = truncate_utf8(&self.message, MAX_ERROR_MESSAGE);
        let mut out = Vec::with_capacity(2 + msg.len());
        out.extend_from_slice(&(self.code as u16).to_le_bytes());
        out.extend_from_slice(msg.as_bytes());
        out
    }

    pub fn decode(p: &[u8]) -> Result<Self, FrameError> {
        let mut r = PayloadReader::new(p);
        let code = ErrorCode::from_u16(r.u16()?);
        let msg = r.rest();
        if msg.len() > MAX_ERROR_MESSAGE {
            return Err(FrameError::InvalidPayload("error message too long"));
        }
        Ok(Self {
            code,
            message: String::from_utf8_lossy(msg).into_owned(),
        })
    }
}

pub(crate) fn truncate_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}
