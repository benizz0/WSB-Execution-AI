//! Agent main loop: reads requests from the host-to-guest file, executes
//! processes and writes results to the guest-to-host file.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

use super::log;
use super::process::RunningProcess;
use crate::protocol::{
    ErrorCode, ErrorPayload, ExecRequest, ExitReason, ExitStatus, Frame, FrameReader, HEADER_LEN,
    Hello, MAX_SUPPORTED_VERSION, MIN_SUPPORTED_VERSION, MessageType, ReadError, SESSION_STREAM,
    negotiate_version, write_frame,
};

/// Bytes kept free at the end of the guest-to-host file to report a
/// transport-limit error before stopping.
const LIMIT_RESERVE: u64 = 8 * 1024;
use crate::transport::{
    FileReader, FileWriter, G2H_FORMAT, H2G_FORMAT, PollConfig, TransportError,
};
use crate::win;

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
    processes: HashMap<u32, RunningProcess>,
    writer_failed: Arc<AtomicBool>,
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
    let soft_limit = cfg.max_file_size.saturating_sub(LIMIT_RESERVE);
    let writer_thread = thread::spawn(move || {
        for f in out_rx {
            let len = (HEADER_LEN + f.payload.len()) as u64;
            if writer.len() + len > soft_limit {
                // Use the reserve to tell the host why the session ends.
                let msg = format!(
                    "guest-to-host transport limit reached ({} bytes), stopping the session",
                    writer.len()
                );
                log(&msg);
                let err = ErrorPayload::new(ErrorCode::TransportLimit, msg);
                let _ = write_frame(
                    &mut writer,
                    &Frame::new(MessageType::Error, SESSION_STREAM, err.encode()),
                    max_payload_out,
                );
                failed.store(true, Ordering::SeqCst);
                break;
            }
            if let Err(e) = write_frame(&mut writer, &f, max_payload_out) {
                log(&format!("writer stopped: {e}"));
                failed.store(true, Ordering::SeqCst);
                break;
            }
        }
    });

    let mut agent = Agent {
        cfg,
        out: out_tx,
        processes: HashMap::new(),
        writer_failed,
    };
    let result = agent.main_loop(&mut frames);
    agent.kill_all(ExitReason::AgentShutdown);
    agent.wait_all(Duration::from_secs(5));
    let shutdown_ack = matches!(result, Ok(true));
    if shutdown_ack {
        let _ = agent
            .out
            .send(Frame::empty(MessageType::Shutdown, SESSION_STREAM));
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
    fn send(&self, frame: Frame) {
        let _ = self.out.send(frame);
    }

    fn send_error(&self, stream_id: u32, code: ErrorCode, msg: impl Into<String>) {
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
            let deadline = Instant::now() + Duration::from_millis(250);
            match frames.read_frame(Some(deadline), None) {
                Ok(frame) => {
                    if self.dispatch(frame) {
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
        let fail = |agent: &Self, code: ErrorCode, msg: String| {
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
