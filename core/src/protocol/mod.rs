//! Binary protocol on top of the file transport.

pub mod desktop;
pub mod frame;

use std::fmt;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

pub use frame::*;

use crate::transport::{FileReader, FileWriter, TransportError};

const READ_CHUNK: usize = 64 * 1024;

#[derive(Debug)]
pub enum ReadError {
    Transport(TransportError),
    /// The stream is corrupt: the session must be stopped (no resync).
    Frame(FrameError),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(e) => write!(f, "{e}"),
            Self::Frame(e) => write!(f, "invalid frame: {e}"),
        }
    }
}

impl std::error::Error for ReadError {}

impl From<TransportError> for ReadError {
    fn from(e: TransportError) -> Self {
        Self::Transport(e)
    }
}

impl ReadError {
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Transport(TransportError::TimedOut))
    }
}

/// Reassembles complete frames from a [`FileReader`].
///
/// Memory use is bounded by `HEADER_LEN + max_payload + READ_CHUNK`: the
/// header is validated (including the payload length) before the payload is
/// buffered.
pub struct FrameReader {
    reader: FileReader,
    buf: Vec<u8>,
    start: usize,
    max_payload: u32,
}

impl FrameReader {
    pub fn new(reader: FileReader, max_payload: u32) -> Self {
        Self {
            reader,
            buf: Vec::new(),
            start: 0,
            max_payload,
        }
    }

    pub fn transport(&mut self) -> &mut FileReader {
        &mut self.reader
    }

    /// File offset of the start of the next (not yet returned) frame.
    pub fn boundary_offset(&self) -> Option<u64> {
        let pending = (self.buf.len() - self.start) as u64;
        self.reader.offset().checked_sub(pending)
    }

    /// Read the next complete frame.
    pub fn read_frame(
        &mut self,
        deadline: Option<Instant>,
        cancel: Option<&AtomicBool>,
    ) -> Result<Frame, ReadError> {
        loop {
            match Frame::try_decode(&self.buf[self.start..], self.max_payload) {
                Ok(Some((frame, used))) => {
                    self.start += used;
                    if self.start == self.buf.len() {
                        self.buf.clear();
                        self.start = 0;
                    }
                    return Ok(frame);
                }
                Ok(None) => {}
                Err(e) => return Err(ReadError::Frame(e)),
            }
            // Compact before growing.
            if self.start > 0 {
                self.buf.drain(..self.start);
                self.start = 0;
            }
            let old = self.buf.len();
            self.buf.resize(old + READ_CHUNK, 0);
            let res = self.reader.read(&mut self.buf[old..], deadline, cancel);
            match res {
                Ok(n) => self.buf.truncate(old + n),
                Err(e) => {
                    self.buf.truncate(old);
                    return Err(e.into());
                }
            }
        }
    }
}

/// Encode and append one frame.
pub fn write_frame(
    writer: &mut FileWriter,
    frame: &Frame,
    max_payload: u32,
) -> Result<(), TransportError> {
    let bytes = frame
        .encode(max_payload)
        .map_err(|e| TransportError::Io(std::io::Error::other(e.to_string())))?;
    writer.write_all(&bytes)
}
