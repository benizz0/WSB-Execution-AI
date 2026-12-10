//! File-based transport: a pair of files acting as a bidirectional byte
//! stream (one file per direction). See `file_stream` for the formats.

pub mod file_stream;

pub use file_stream::{
    DEFAULT_MAX_FILE_SIZE, FileReader, FileWriter, Format, PollConfig, TransportError,
    create_transport_file, verify_regular_file,
};

/// Host -> guest direction: log format (see module docs of `file_stream`).
pub const H2G_FORMAT: Format = Format::Log;
/// Guest -> host direction: plain append.
pub const G2H_FORMAT: Format = Format::Append;
