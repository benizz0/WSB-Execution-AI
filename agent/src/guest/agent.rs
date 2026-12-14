//! Agent main loop: reads requests from the host-to-guest file, executes
//! processes and writes results to the guest-to-host file.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::log;
use super::process::RunningProcess;
use crate::protocol::{
    ErrorCode, ErrorPayload, ExecRequest, ExitReason, ExitStatus, Frame, FrameReader, HEADER_LEN,
    Hello, MAX_SUPPORTED_VERSION, MIN_SUPPORTED_VERSION, MessageType, ReadError, Rotate,
    SESSION_STREAM, negotiate_version, write_frame,
};

/// Bytes kept free at the end of the guest-to-host file to report a
/// transport-limit error (or to close the segment) before stopping.
const LIMIT_RESERVE: u64 = 8 * 1024;
use crate::transport::file_stream::segment_path;
use crate::transport::{
    FileReader, FileWriter, G2H_FORMAT, H2G_FORMAT, PollConfig, TransportError,
};
use crate::win;

/// How long the files of a new segment may take to appear in the mapped
/// folders after the host announced them.
const SEGMENT_OPEN_WAIT: Duration = Duration::from_secs(10);
/// How long the writer waits for the host to start the next segment when
/// the guest-to-host file is full, before it reports the transport limit.
/// Shorter than the host's peer-silence limit (20 s).
const ROTATION_WAIT: Duration = Duration::from_secs(15);
/// Frames of the main thread waiting for room in the writer queue.
const MAX_BACKLOG: usize = 1024;

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub tx_path: PathBuf,
    pub rx_path: PathBuf,
    pub log_path: Option<PathBuf>,
    pub poll: PollConfig,
    pub max_file_size: u64,
    pub max_payload: u32,
    pub max_processes: usize,
    /// A process whose client sent no heartbeat for this long is killed.
    pub client_timeout: Duration,
    pub handshake_timeout: Duration,
    pub poweroff_on_shutdown: bool,
    pub flush_each_write: bool,
    /// Read the host-to-guest file with FILE_FLAG_NO_BUFFERING (required in
    /// Windows Sandbox, see transport docs).
    pub unbuffered_reads: bool,
}

impl AgentConfig {
    pub fn new(tx_path: PathBuf, rx_path: PathBuf) -> Self {
        Self {
            tx_path,
            rx_path,
            log_path: None,
            poll: PollConfig::default(),
            max_file_size: crate::transport::DEFAULT_MAX_FILE_SIZE,
            max_payload: crate::protocol::DEFAULT_MAX_PAYLOAD,
            max_processes: 16,
            client_timeout: Duration::from_secs(30),
            handshake_timeout: Duration::from_secs(60),
            poweroff_on_shutdown: false,
            flush_each_write: false,
            unbuffered_reads: true,
        }
    }
}

/// One agent per transport file: mutex named after the FNV-1a hash of the
/// normalized path (`namespace` is `Global` or `Local`).
pub(super) fn instance_mutex_name(namespace: &str, kind: &str, tx_path: &Path) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in tx_path.to_string_lossy().to_lowercase().bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{namespace}\\wsb-bridge-{kind}-{h:016x}")
}

pub(super) fn agent_info() -> String {
    let var = |k: &str| std::env::var(k).unwrap_or_default();
    format!(
        "computer={};user={};domain={};agent_version={};build={}",
        var("COMPUTERNAME"),
        var("USERNAME"),
        var("USERDOMAIN"),
        env!("CARGO_PKG_VERSION"),
        wsb_core::BUILD_ID
    )
}

struct Agent {
    cfg: AgentConfig,
    out: SyncSender<Frame>,
    /// Frames of the main thread not yet accepted by the writer queue: the
    /// main thread never blocks on a full queue, so it keeps reading the
    /// host's frames (and the rotation that frees the queue).
    backlog: VecDeque<Frame>,
    /// Host frames read while a rotation notice waits in `backlog`: they
    /// are dispatched once the notice is in the writer queue. The output
    /// pumps of a process send straight to that queue, so a process
    /// started earlier could get its output into the guest-to-host file
    /// of the previous segment, which a client that opened the new one
    /// never reads. Not bounded: `Rotate` frames are still read and handled
    /// at once (the writer may need the next segment to take the notice),
    /// so the agent never stops reading; these frames come from the host,
    /// which writes the host-to-guest files, and only for as long as the
    /// writer queue stays full.
    deferred: VecDeque<Frame>,
    processes: HashMap<u32, RunningProcess>,
    writer_failed: Arc<AtomicBool>,
    /// Segment of the host-to-guest file being read.
    segment: u64,
    /// Guest-to-host files opened for the writer thread.
    rotations: Rotations,
}

// ---------------------------------------------------------------------------
// Transport segments
// ---------------------------------------------------------------------------

/// Guest-to-host file of a segment, opened by the thread that read the
/// host's `Rotate` and handed over to the thread that writes.
pub(super) struct Rotation {
    segment: u64,
    writer: FileWriter,
}

type Rotations = Arc<Mutex<VecDeque<Rotation>>>;

/// Check a `Rotate` frame read from the host: it must name the next
/// segment (a replayed or skipped number is refused) and be the last frame
/// of its file.
pub(super) fn accept_rotation(
    frames: &mut FrameReader,
    current: u64,
    payload: &[u8],
) -> Result<u64, String> {
    let r = Rotate::decode(payload).map_err(|e| format!("invalid rotation: {e}"))?;
    if Some(r.segment) != current.checked_add(1) {
        return Err(format!(
            "rotation to segment {} refused: the current segment is {current}",
            r.segment
        ));
    }
    let boundary = frames.boundary_offset();
    if boundary != Some(frames.transport().offset()) {
        return Err("data after the rotation frame".into());
    }
    Ok(r.segment)
}

/// Retry while the file is not visible yet.
fn open_retrying<T>(
    path: &Path,
    until: Instant,
    mut open: impl FnMut() -> Result<T, TransportError>,
) -> Result<T, String> {
    loop {
        match open() {
            Ok(v) => return Ok(v),
            Err(TransportError::Io(e))
                if e.kind() == io::ErrorKind::NotFound && Instant::now() < until =>
            {
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(format!("open {}: {e}", path.display())),
        }
    }
}

/// Settings of the transport files of one agent.
pub(super) struct SegmentFiles<'a> {
    pub tx: &'a Path,
    pub rx: &'a Path,
    pub poll: PollConfig,
    pub capacity: u64,
    pub unbuffered: bool,
    pub flush_each_write: bool,
}

/// Open the pair of `segment`, created by the host: the host-to-guest file
/// must carry that number and the guest-to-host file must be empty.
pub(super) fn open_segment(
    files: &SegmentFiles<'_>,
    segment: u64,
) -> Result<(FileReader, FileWriter), String> {
    let until = Instant::now() + SEGMENT_OPEN_WAIT;
    let tx = segment_path(files.tx, segment);
    let rx = segment_path(files.rx, segment);
    let mut reader = open_retrying(&tx, until, || {
        FileReader::open(
            &tx,
            H2G_FORMAT,
            files.poll,
            files.capacity,
            files.unbuffered,
            None,
        )
    })?;
    let found = reader
        .segment()
        .map_err(|e| format!("{}: {e}", tx.display()))?;
    if found != segment {
        return Err(format!(
            "{} is segment {found}, expected {segment}",
            tx.display()
        ));
    }
    let writer = open_retrying(&rx, until, || {
        FileWriter::open(
            &rx,
            G2H_FORMAT,
            files.capacity,
            files.flush_each_write,
            false,
            None,
        )
    })?;
    if !writer.is_empty() {
        return Err(format!("{} is not empty", rx.display()));
    }
    Ok((reader, writer))
}

/// The writer thread: appends the frames of every thread to the
/// guest-to-host file, asks the host for the next segment once the file is
/// half full, and switches files when the main thread has read the host's
/// `Rotate`. When the file is full, it waits for the rotation (the queue
/// then fills up and the processes' output waits, as on a full pipe).
pub(super) struct WriteLoop {
    pub writer: FileWriter,
    pub segment: u64,
    pub rotations: Rotations,
    pub soft_limit: u64,
    /// Length from which the next segment is requested.
    pub request_at: u64,
    pub requested: bool,
    pub max_payload: u32,
    pub rotation_wait: Duration,
}

impl WriteLoop {
    pub fn run(mut self, frames: Receiver<Frame>) -> Result<(), String> {
        for f in frames {
            if f.stream_id == SESSION_STREAM && f.msg_type == MessageType::Rotate {
                // The main thread's notice; already done if the writer
                // had to wait for this rotation.
                let seg = Rotate::decode(&f.payload).map_err(|e| e.to_string())?;
                if seg.segment > self.segment {
                    self.switch()?;
                }
                continue;
            }
            self.write(&f)?;
        }
        Ok(())
    }

    fn write(&mut self, f: &Frame) -> Result<(), String> {
        let len = (HEADER_LEN + f.payload.len()) as u64;
        while self.writer.len() + len > self.soft_limit {
            if self.writer.is_empty() {
                return Err(self.limit_reached("a frame is larger than the transport file"));
            }
            self.request_rotation()?;
            self.wait_rotation()?;
        }
        write_frame(&mut self.writer, f, self.max_payload)
            .map_err(|e| format!("writer stopped: {e}"))?;
        if self.writer.len() > self.request_at {
            self.request_rotation()?;
        }
        Ok(())
    }

    /// Ask the host for the next segment, once per segment. Sent after the
    /// data that crossed the threshold: the host checks how far into the
    /// file a request comes.
    fn request_rotation(&mut self) -> Result<(), String> {
        if self.requested {
            return Ok(());
        }
        self.requested = true;
        let next = Rotate {
            segment: self.segment + 1,
        };
        log(&format!(
            "guest-to-host file at {} bytes, asking for segment {}",
            self.writer.len(),
            next.segment
        ));
        let req = Frame::new(MessageType::RotateRequest, SESSION_STREAM, next.encode());
        write_frame(&mut self.writer, &req, self.max_payload)
            .map_err(|e| format!("writer stopped: {e}"))
    }

    fn wait_rotation(&mut self) -> Result<(), String> {
        let until = Instant::now() + self.rotation_wait;
        loop {
            let ready = self
                .rotations
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .front()
                .is_some_and(|r| r.segment == self.segment + 1);
            if ready {
                return self.switch();
            }
            if Instant::now() >= until {
                return Err(self.limit_reached(&format!(
                    "no new segment from the host within {}s",
                    self.rotation_wait.as_secs()
                )));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Close the current file with a `Rotate` frame and continue in the
    /// next one.
    fn switch(&mut self) -> Result<(), String> {
        let next = self.segment + 1;
        let r = {
            let mut q = self.rotations.lock().unwrap_or_else(|e| e.into_inner());
            match q.front() {
                Some(r) if r.segment == next => q.pop_front(),
                _ => None,
            }
        }
        .ok_or_else(|| format!("segment {next} was not opened"))?;
        // Inside the reserve: always fits.
        let marker = Frame::new(
            MessageType::Rotate,
            SESSION_STREAM,
            Rotate { segment: next }.encode(),
        );
        write_frame(&mut self.writer, &marker, self.max_payload)
            .map_err(|e| format!("writer stopped: {e}"))?;
        self.writer = r.writer;
        self.segment = next;
        self.requested = false;
        log(&format!("guest-to-host switched to segment {next}"));
        Ok(())
    }

    /// Use the reserve to tell the host why the session ends.
    fn limit_reached(&mut self, why: &str) -> String {
        let msg = format!(
            "guest-to-host transport limit reached ({} bytes, {why}), stopping the session",
            self.writer.len()
        );
        log(&msg);
        let err = ErrorPayload::new(ErrorCode::TransportLimit, msg.clone());
        let _ = write_frame(
            &mut self.writer,
            &Frame::new(MessageType::Error, SESSION_STREAM, err.encode()),
            self.max_payload,
        );
        msg
    }
}

pub fn run(cfg: AgentConfig) -> Result<(), String> {
    if let Some(p) = &cfg.log_path {
        super::init_log(p);
    }
    let _instance = win::single_instance(&instance_mutex_name("Global", "agent", &cfg.tx_path))
        .map_err(|e| format!("cannot create instance mutex: {e}"))?
        .ok_or("another agent is already serving this transport")?;

    let reader = FileReader::open(
        &cfg.tx_path,
        H2G_FORMAT,
        cfg.poll,
        cfg.max_file_size,
        cfg.unbuffered_reads,
        None,
    )
    .map_err(|e| format!("open {}: {e}", cfg.tx_path.display()))?;
    let mut writer = FileWriter::open(
        &cfg.rx_path,
        G2H_FORMAT,
        cfg.max_file_size,
        cfg.flush_each_write,
        false,
        None,
    )
    .map_err(|e| format!("open {}: {e}", cfg.rx_path.display()))?;
    let mut frames = FrameReader::new(reader, cfg.max_payload);

    // --- Handshake -------------------------------------------------------
    let max_payload_out = handshake(
        &mut frames,
        &mut writer,
        cfg.max_payload,
        cfg.handshake_timeout,
        agent_info(),
    )?;

    // --- Writer thread ---------------------------------------------------
    let (out_tx, out_rx) = mpsc::sync_channel::<Frame>(256);
    let writer_failed = Arc::new(AtomicBool::new(false));
    let failed = writer_failed.clone();
    let rotations = Rotations::default();
    let write_loop = WriteLoop {
        writer,
        segment: 0,
        rotations: rotations.clone(),
        soft_limit: cfg.max_file_size.saturating_sub(LIMIT_RESERVE),
        request_at: cfg.max_file_size / 2,
        requested: false,
        max_payload: max_payload_out,
        rotation_wait: ROTATION_WAIT,
    };
    let writer_thread = thread::spawn(move || {
        if let Err(e) = write_loop.run(out_rx) {
            log(&e);
            failed.store(true, Ordering::SeqCst);
        }
    });

    let mut agent = Agent {
        cfg,
        out: out_tx,
        backlog: VecDeque::new(),
        deferred: VecDeque::new(),
        processes: HashMap::new(),
        writer_failed,
        segment: 0,
        rotations,
    };
    let result = agent.main_loop(&mut frames);
    agent.kill_all(ExitReason::AgentShutdown);
    agent.wait_all(Duration::from_secs(5));
    let shutdown_ack = matches!(result, Ok(true));
    if shutdown_ack {
        agent.send(Frame::empty(MessageType::Shutdown, SESSION_STREAM));
    }
    // Hand what is left to the writer (it may wait for a rotation, then
    // give up: bounded by ROTATION_WAIT).
    for f in agent.backlog.drain(..) {
        let _ = agent.out.send(f);
    }
    let poweroff = agent.cfg.poweroff_on_shutdown && shutdown_ack;
    drop(agent);
    let wait_until = Instant::now() + Duration::from_secs(5);
    while !writer_thread.is_finished() && Instant::now() < wait_until {
        thread::sleep(Duration::from_millis(10));
    }
    if poweroff {
        log("powering off the sandbox");
        let _ = std::process::Command::new("shutdown.exe")
            .args(["/s", "/t", "0"])
            .spawn();
    }
    result.map(|_| ())
}

/// Wait for the host Hello, negotiate the version and answer. Returns the
/// maximum payload to use when writing to the host.
pub(super) fn handshake(
    frames: &mut FrameReader,
    writer: &mut FileWriter,
    max_payload: u32,
    timeout: Duration,
    info: String,
) -> Result<u32, String> {
    let deadline = Instant::now() + timeout;
    let hello_frame = frames
        .read_frame(Some(deadline), None)
        .map_err(|e| format!("waiting for host hello: {e}"))?;
    if hello_frame.msg_type != MessageType::Hello || hello_frame.stream_id != SESSION_STREAM {
        return Err("first frame is not a session Hello".into());
    }
    let host_hello = Hello::decode(&hello_frame.payload).map_err(|e| e.to_string())?;
    let max_payload_out = max_payload.min(host_hello.max_payload.max(64 * 1024));
    let Some(version) = negotiate_version(host_hello.min_version, host_hello.max_version) else {
        let err = ErrorPayload::new(
            ErrorCode::VersionMismatch,
            format!(
                "host supports v{}..v{}, agent supports v{}..v{}",
                host_hello.min_version,
                host_hello.max_version,
                MIN_SUPPORTED_VERSION,
                MAX_SUPPORTED_VERSION
            ),
        );
        let _ = write_frame(
            writer,
            &Frame::new(MessageType::Error, SESSION_STREAM, err.encode()),
            max_payload_out,
        );
        return Err(err.message);
    };
    let reply = Hello {
        min_version: MIN_SUPPORTED_VERSION,
        max_version: MAX_SUPPORTED_VERSION,
        selected_version: version,
        pid: std::process::id(),
        max_payload,
        info,
    };
    write_frame(
        writer,
        &Frame::new(MessageType::Hello, SESSION_STREAM, reply.encode()),
        max_payload_out,
    )
    .map_err(|e| format!("writing hello: {e}"))?;
    log(&format!("handshake done, protocol v{version}"));
    Ok(max_payload_out)
}

impl Agent {
    /// Queue a frame for the writer thread without blocking. Past
    /// MAX_BACKLOG frames are dropped, except rotation notices: the writer
    /// needs them to switch files, and a notice in the backlog is what
    /// holds back the frames of the new segment (see `deferred`).
    fn send(&mut self, frame: Frame) {
        let notice = frame.stream_id == SESSION_STREAM && frame.msg_type == MessageType::Rotate;
        if self.backlog.len() >= MAX_BACKLOG && !notice {
            log(&format!(
                "stream {}: writer queue full, {:?} frame dropped",
                frame.stream_id, frame.msg_type
            ));
            return;
        }
        self.backlog.push_back(frame);
        self.flush_backlog();
    }

    /// A rotation notice is still waiting for room in the writer queue.
    fn rotation_pending(&self) -> bool {
        self.backlog
            .iter()
            .any(|f| f.stream_id == SESSION_STREAM && f.msg_type == MessageType::Rotate)
    }

    /// Dispatch a host frame, or keep it while a rotation notice waits.
    /// Returns true when the session must stop (Shutdown received).
    fn receive(&mut self, frame: Frame) -> bool {
        if self.rotation_pending() || !self.deferred.is_empty() {
            self.deferred.push_back(frame);
            return false;
        }
        self.dispatch(frame)
    }

    /// Dispatch the kept frames, in order, once no rotation notice waits.
    fn dispatch_deferred(&mut self) -> bool {
        while !self.rotation_pending() {
            let Some(f) = self.deferred.pop_front() else {
                break;
            };
            if self.dispatch(f) {
                return true;
            }
        }
        false
    }

    fn flush_backlog(&mut self) {
        while let Some(f) = self.backlog.pop_front() {
            match self.out.try_send(f) {
                Ok(()) => {}
                Err(TrySendError::Full(f)) => {
                    self.backlog.push_front(f);
                    break;
                }
                Err(TrySendError::Disconnected(_)) => {
                    self.backlog.clear();
                    break;
                }
            }
        }
    }

    /// Switch to the segment announced by the host's `Rotate` frame: the
    /// next frames come from its host-to-guest file, and the writer closes
    /// the current guest-to-host file once it has written what was queued
    /// before.
    fn rotate(&mut self, frames: &mut FrameReader, payload: &[u8]) -> Result<(), String> {
        let seg = accept_rotation(frames, self.segment, payload)?;
        let files = SegmentFiles {
            tx: &self.cfg.tx_path,
            rx: &self.cfg.rx_path,
            poll: self.cfg.poll,
            capacity: self.cfg.max_file_size,
            unbuffered: self.cfg.unbuffered_reads,
            flush_each_write: self.cfg.flush_each_write,
        };
        let (reader, writer) = open_segment(&files, seg)?;
        self.rotations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(Rotation {
                segment: seg,
                writer,
            });
        *frames = FrameReader::new(reader, self.cfg.max_payload);
        self.segment = seg;
        self.send(Frame::new(
            MessageType::Rotate,
            SESSION_STREAM,
            Rotate { segment: seg }.encode(),
        ));
        log(&format!("host-to-guest switched to segment {seg}"));
        Ok(())
    }

    fn send_error(&mut self, stream_id: u32, code: ErrorCode, msg: impl Into<String>) {
        let p = ErrorPayload::new(code, msg);
        log(&format!(
            "stream {stream_id}: error {:?}: {}",
            p.code, p.message
        ));
        self.send(Frame::new(MessageType::Error, stream_id, p.encode()));
    }

    /// Returns Ok(true) on a requested shutdown.
    fn main_loop(&mut self, frames: &mut FrameReader) -> Result<bool, String> {
        loop {
            if self.dispatch_deferred() {
                return Ok(true);
            }
            let wait = if self.deferred.is_empty() { 250 } else { 5 };
            let deadline = Instant::now() + Duration::from_millis(wait);
            match frames.read_frame(Some(deadline), None) {
                Ok(frame)
                    if frame.stream_id == SESSION_STREAM
                        && frame.msg_type == MessageType::Rotate =>
                {
                    if let Err(e) = self.rotate(frames, &frame.payload) {
                        let msg = format!("transport rotation failed, stopping the session: {e}");
                        self.send_error(SESSION_STREAM, ErrorCode::RotationFailed, msg.clone());
                        return Err(msg);
                    }
                }
                Ok(frame) => {
                    if self.receive(frame) {
                        return Ok(true);
                    }
                }
                Err(e) if e.is_timeout() => {}
                Err(ReadError::Frame(e)) => {
                    let msg = format!("invalid frame from host, stopping session: {e}");
                    self.send_error(SESSION_STREAM, ErrorCode::Protocol, msg.clone());
                    return Err(msg);
                }
                Err(ReadError::Transport(TransportError::LimitReached { size, limit })) => {
                    return Err(format!("host-to-guest file limit reached ({size}/{limit})"));
                }
                Err(e) => return Err(format!("transport error: {e}")),
            }
            self.housekeeping();
            if self.writer_failed.load(Ordering::SeqCst) {
                return Err("guest-to-host writer failed".into());
            }
        }
    }

    fn housekeeping(&mut self) {
        self.flush_backlog();
        let finished: Vec<u32> = self
            .processes
            .iter()
            .filter(|(_, p)| p.is_finished())
            .map(|(id, _)| *id)
            .collect();
        for id in finished {
            if let Some(mut p) = self.processes.remove(&id) {
                p.join();
                log(&format!("stream {id}: process {} finished", p.pid));
            }
        }
        for p in self.processes.values() {
            if p.last_heartbeat.elapsed() > self.cfg.client_timeout {
                log(&format!(
                    "stream {}: client lost, killing process",
                    p.stream_id
                ));
                p.kill(ExitReason::ClientLost);
            }
        }
    }

    /// Returns true when the session must stop (Shutdown received).
    fn dispatch(&mut self, f: Frame) -> bool {
        let sid = f.stream_id;
        match f.msg_type {
            MessageType::Heartbeat => {
                if let Some(p) = self.processes.get_mut(&sid) {
                    p.last_heartbeat = Instant::now();
                }
                self.send(Frame::new(MessageType::Heartbeat, sid, f.payload));
            }
            MessageType::Exec => self.exec(sid, &f.payload),
            MessageType::Stdin => match self.processes.get(&sid) {
                Some(p) => {
                    if let Err(e) = p.write_stdin(f.payload) {
                        self.send_error(sid, ErrorCode::StdinOverflow, e);
                    }
                }
                None => log(&format!("stream {sid}: stdin for unknown stream ignored")),
            },
            MessageType::StdinEof => {
                if let Some(p) = self.processes.get_mut(&sid) {
                    p.close_stdin();
                }
            }
            MessageType::Kill => {
                if let Some(p) = self.processes.get(&sid) {
                    log(&format!("stream {sid}: kill requested"));
                    p.kill(ExitReason::Killed);
                }
            }
            MessageType::Shutdown if sid == SESSION_STREAM => {
                log("shutdown requested");
                return true;
            }
            other => {
                self.send_error(
                    sid,
                    ErrorCode::Protocol,
                    format!("unexpected message {other:?} from host"),
                );
            }
        }
        false
    }

    fn exec(&mut self, sid: u32, payload: &[u8]) {
        let fail = |agent: &mut Self, code: ErrorCode, msg: String| {
            agent.send_error(sid, code, msg);
            let st = ExitStatus {
                code: -1,
                reason: ExitReason::SpawnFailed,
            };
            agent.send(Frame::new(MessageType::Exit, sid, st.encode()));
        };
        if sid == SESSION_STREAM {
            self.send_error(sid, ErrorCode::Protocol, "exec on session stream");
            return;
        }
        if self.processes.contains_key(&sid) {
            self.send_error(sid, ErrorCode::DuplicateStream, "stream already in use");
            return;
        }
        if self.processes.len() >= self.cfg.max_processes {
            fail(
                self,
                ErrorCode::LimitReached,
                "too many concurrent processes".into(),
            );
            return;
        }
        let req = match ExecRequest::decode(payload) {
            Ok(r) => r,
            Err(e) => return fail(self, ErrorCode::Protocol, e.to_string()),
        };
        match RunningProcess::spawn(sid, &req, self.out.clone()) {
            Ok(p) => {
                log(&format!(
                    "stream {sid}: started pid {} ({:?})",
                    p.pid, req.mode
                ));
                self.processes.insert(sid, p);
            }
            Err(e) => fail(
                self,
                ErrorCode::SpawnFailed,
                format!("cannot start process: {e}"),
            ),
        }
    }

    fn kill_all(&self, reason: ExitReason) {
        for p in self.processes.values() {
            p.kill(reason);
        }
    }

    fn wait_all(&mut self, max: Duration) {
        let until = Instant::now() + max;
        while self.processes.values().any(|p| !p.is_finished()) && Instant::now() < until {
            thread::sleep(Duration::from_millis(10));
        }
        for (_, mut p) in self.processes.drain() {
            if p.is_finished() {
                p.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::DEFAULT_MAX_PAYLOAD;
    use crate::transport::create_transport_file;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("wsbb-agent-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn rx_writer(path: &Path, cap: u64) -> FileWriter {
        create_transport_file(path, G2H_FORMAT, cap).unwrap();
        FileWriter::open(path, G2H_FORMAT, cap, false, false, None).unwrap()
    }

    fn frames_of(path: &Path, cap: u64) -> Vec<Frame> {
        let r =
            FileReader::open(path, G2H_FORMAT, PollConfig::default(), cap, false, None).unwrap();
        let mut fr = FrameReader::new(r, DEFAULT_MAX_PAYLOAD);
        let mut out = Vec::new();
        loop {
            match fr.read_frame(Some(Instant::now() + Duration::from_millis(100)), None) {
                Ok(f) => out.push(f),
                Err(e) if e.is_timeout() => return out,
                Err(e) => panic!("{e}"),
            }
        }
    }

    fn output(n: u8) -> Frame {
        Frame::new(MessageType::Stdout, 1, vec![n; 1000])
    }

    fn write_loop(writer: FileWriter, cap: u64, rotations: Rotations, wait: Duration) -> WriteLoop {
        WriteLoop {
            writer,
            segment: 0,
            rotations,
            soft_limit: cap - 512,
            request_at: cap / 2,
            requested: false,
            max_payload: DEFAULT_MAX_PAYLOAD,
            rotation_wait: wait,
        }
    }

    #[test]
    fn writer_requests_waits_for_and_switches_segments() {
        let d = tmp("rotate");
        let cap = 4096;
        let rx0 = d.join("stream.bin");
        let rotations = Rotations::default();
        let wl = write_loop(rx_writer(&rx0, cap), cap, rotations.clone(), ROTATION_WAIT);
        let (tx, rx) = mpsc::sync_channel(16);
        let t = thread::spawn(move || wl.run(rx));
        for n in 0..4 {
            tx.send(output(n)).unwrap();
        }
        // The fourth frame does not fit: the writer waits for the rotation.
        thread::sleep(Duration::from_millis(200));
        let rx1 = d.join("stream.1.bin");
        rotations.lock().unwrap().push_back(Rotation {
            segment: 1,
            writer: rx_writer(&rx1, cap),
        });
        tx.send(Frame::new(
            MessageType::Rotate,
            SESSION_STREAM,
            Rotate { segment: 1 }.encode(),
        ))
        .unwrap();
        tx.send(output(4)).unwrap();
        drop(tx);
        t.join().unwrap().unwrap();

        let old = frames_of(&rx0, cap);
        let kinds: Vec<_> = old.iter().map(|f| f.msg_type).collect();
        assert_eq!(
            kinds,
            [
                MessageType::Stdout,
                MessageType::Stdout,
                MessageType::Stdout,
                MessageType::RotateRequest,
                MessageType::Rotate,
            ]
        );
        assert_eq!(Rotate::decode(&old[3].payload).unwrap().segment, 1);
        assert_eq!(Rotate::decode(&old[4].payload).unwrap().segment, 1);
        let new = frames_of(&rx1, cap);
        assert_eq!(new, [output(3), output(4)]);
    }

    #[test]
    fn writer_reports_the_limit_without_rotation() {
        let d = tmp("limit");
        let cap = 4096;
        let rx0 = d.join("stream.bin");
        let wl = write_loop(
            rx_writer(&rx0, cap),
            cap,
            Rotations::default(),
            Duration::from_millis(200),
        );
        let (tx, rx) = mpsc::sync_channel(16);
        for n in 0..4 {
            tx.send(output(n)).unwrap();
        }
        drop(tx);
        let err = wl.run(rx).unwrap_err();
        assert!(err.contains("limit"), "{err}");
        let frames = frames_of(&rx0, cap);
        let last = frames.last().unwrap();
        assert_eq!(last.msg_type, MessageType::Error);
        let p = ErrorPayload::decode(&last.payload).unwrap();
        assert_eq!(p.code, ErrorCode::TransportLimit);
        assert!(std::fs::metadata(&rx0).unwrap().len() <= cap);
    }

    #[test]
    fn frames_wait_for_a_queued_rotation_notice() {
        let d = tmp("barrier");
        let (tx, rx) = mpsc::sync_channel(1);
        let mut agent = Agent {
            cfg: AgentConfig::new(d.join("tx.bin"), d.join("rx.bin")),
            out: tx,
            backlog: VecDeque::new(),
            deferred: VecDeque::new(),
            processes: HashMap::new(),
            writer_failed: Arc::new(AtomicBool::new(false)),
            segment: 1,
            rotations: Rotations::default(),
        };
        // Writer queue full: the notice stays in the backlog.
        agent.send(output(0));
        let notice = Frame::new(
            MessageType::Rotate,
            SESSION_STREAM,
            Rotate { segment: 1 }.encode(),
        );
        agent.send(notice.clone());
        assert!(agent.rotation_pending());
        // A frame of the new segment is kept, not dispatched.
        let hb = Frame::new(MessageType::Heartbeat, 7, Vec::new());
        assert!(!agent.receive(hb.clone()));
        assert_eq!(agent.deferred.len(), 1);
        assert!(!agent.dispatch_deferred());
        assert_eq!(agent.deferred.len(), 1);
        // The writer takes a frame: the notice goes in, then the kept frame
        // is dispatched (its answer comes after the notice).
        assert_eq!(rx.recv().unwrap(), output(0));
        agent.flush_backlog();
        assert!(!agent.rotation_pending());
        assert_eq!(rx.recv().unwrap(), notice);
        assert!(!agent.dispatch_deferred());
        assert!(agent.deferred.is_empty());
        assert_eq!(rx.recv().unwrap(), hb);
        // With nothing kept and no notice waiting, frames are dispatched.
        assert!(!agent.receive(hb.clone()));
        assert!(agent.deferred.is_empty());
        assert_eq!(rx.recv().unwrap(), hb);

        // A full backlog drops other frames, never a rotation notice.
        agent.send(output(1));
        for _ in 0..MAX_BACKLOG {
            agent.send(output(2));
        }
        assert_eq!(agent.backlog.len(), MAX_BACKLOG);
        assert!(!agent.rotation_pending());
        agent.send(notice.clone());
        assert!(agent.rotation_pending());
        assert_eq!(agent.backlog.back(), Some(&notice));
    }

    #[test]
    fn only_the_next_segment_is_accepted() {
        let d = tmp("accept");
        let p = d.join("stream.bin");
        create_transport_file(&p, H2G_FORMAT, 4096).unwrap();
        let r = FileReader::open(&p, H2G_FORMAT, PollConfig::default(), 4096, false, None).unwrap();
        let mut fr = FrameReader::new(r, DEFAULT_MAX_PAYLOAD);
        let rot = |n: u64| Rotate { segment: n }.encode();
        assert_eq!(accept_rotation(&mut fr, 2, &rot(3)).unwrap(), 3);
        // Replay of an old segment, a skipped one, the current one.
        for n in [1, 2, 4] {
            assert!(accept_rotation(&mut fr, 2, &rot(n)).is_err(), "segment {n}");
        }
        assert!(accept_rotation(&mut fr, 2, &[3]).is_err());
    }
}
