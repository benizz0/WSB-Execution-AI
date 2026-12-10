//! Remote process execution inside the sandbox.
//!
//! Each process runs in its own Job Object (KILL_ON_JOB_CLOSE) so that a
//! kill, a timeout or the agent exit terminates the whole process tree.
//! stdout/stderr are pumped by dedicated threads (no deadlock when one pipe
//! fills up) and forwarded as raw bytes.

use std::io::{self, Read, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};

use crate::protocol::{ExecMode, ExecRequest, ExitReason, ExitStatus, Frame, MessageType};
use crate::win::{self, Job};

/// Size of one stdout/stderr chunk forwarded to the host.
const OUTPUT_CHUNK: usize = 32 * 1024;
/// Maximum stdin bytes queued for a process before data is rejected.
pub const MAX_PENDING_STDIN: usize = 8 * 1024 * 1024;
/// Time left to descendants to close inherited pipes once the main process
/// exited, before the job is terminated.
const PIPE_DRAIN_GRACE: Duration = Duration::from_secs(2);
const NO_REASON: u8 = 0xFF;

pub struct RunningProcess {
    pub stream_id: u32,
    pub pid: u32,
    pub last_heartbeat: Instant,
    job: Arc<Job>,
    reason: Arc<AtomicU8>,
    stdin: Option<Sender<Vec<u8>>>,
    stdin_pending: Arc<AtomicUsize>,
    monitor: Option<JoinHandle<()>>,
}

fn build_command(req: &ExecRequest) -> Command {
    match req.mode {
        ExecMode::Cmd => {
            let comspec = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
            let mut c = Command::new(comspec);
            // /s: strip the outer quotes and keep the rest verbatim.
            c.raw_arg(format!("/d /s /c \"{}\"", req.args[0]));
            c
        }
        ExecMode::PowerShell => {
            let mut c = Command::new("powershell.exe");
            c.args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-EncodedCommand",
                // Progress records would be serialized as CLIXML on stderr.
                &powershell_encoded(&format!(
                    "$ProgressPreference='SilentlyContinue'\n{}",
                    req.args[0]
                )),
            ]);
            c
        }
        ExecMode::Direct => {
            // std quotes each argument with the MSVC rules: no shell involved.
            let mut c = Command::new(&req.args[0]);
            c.args(&req.args[1..]);
            c
        }
    }
}

/// `-EncodedCommand` expects base64 of the UTF-16LE script. This avoids any
/// quoting issue on the command line.
pub fn powershell_encoded(script: &str) -> String {
    let bytes: Vec<u8> = script
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    base64(&bytes)
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn pump(mut src: impl Read, kind: MessageType, stream_id: u32, out: SyncSender<Frame>) {
    let mut buf = vec![0u8; OUTPUT_CHUNK];
    loop {
        match src.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if out
                    .send(Frame::new(kind, stream_id, buf[..n].to_vec()))
                    .is_err()
                {
                    break;
                }
            }
        }
    }
}

impl RunningProcess {
    pub fn spawn(stream_id: u32, req: &ExecRequest, out: SyncSender<Frame>) -> io::Result<Self> {
        let mut cmd = build_command(req);
        if let Some(cwd) = &req.cwd {
            cmd.current_dir(cwd);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Suspended until it is inside its job: no grandchild can escape.
            .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
        let mut child = cmd.spawn()?;
        let job = match Job::new().and_then(|j| j.assign(&child).map(|_| j)) {
            Ok(j) => Arc::new(j),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };
        if let Err(e) = win::resume_process_threads(child.id()) {
            job.terminate(1);
            let _ = child.wait();
            return Err(e);
        }
        let pid = child.id();

        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let mut stdin = child.stdin.take().expect("piped stdin");

        let o = out.clone();
        let out_thread = thread::spawn(move || pump(stdout, MessageType::Stdout, stream_id, o));
        let o = out.clone();
        let err_thread = thread::spawn(move || pump(stderr, MessageType::Stderr, stream_id, o));

        let (stdin_tx, stdin_rx) = mpsc::channel::<Vec<u8>>();
        let stdin_pending = Arc::new(AtomicUsize::new(0));
        let pending = stdin_pending.clone();
        thread::spawn(move || {
            for chunk in stdin_rx {
                pending.fetch_sub(chunk.len(), Ordering::SeqCst);
                if stdin.write_all(&chunk).and_then(|_| stdin.flush()).is_err() {
                    break;
                }
            }
            // Dropping `stdin` closes the pipe (EOF for the child).
        });

        let reason = Arc::new(AtomicU8::new(NO_REASON));
        let timeout = (req.timeout_ms > 0).then(|| Duration::from_millis(req.timeout_ms as u64));
        let (j, r) = (job.clone(), reason.clone());
        let monitor = thread::spawn(move || {
            monitor(
                child,
                j,
                r,
                timeout,
                [out_thread, err_thread],
                stream_id,
                out,
            )
        });

        Ok(Self {
            stream_id,
            pid,
            last_heartbeat: Instant::now(),
            job,
            reason,
            stdin: Some(stdin_tx),
            stdin_pending,
            monitor: Some(monitor),
        })
    }

    /// Terminate the process tree. The first recorded reason wins.
    pub fn kill(&self, reason: ExitReason) {
        let _ = self.reason.compare_exchange(
            NO_REASON,
            reason as u8,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
        self.job.terminate(1);
    }

    pub fn write_stdin(&self, data: Vec<u8>) -> Result<(), &'static str> {
        let Some(tx) = &self.stdin else {
            return Err("stdin already closed");
        };
        let len = data.len();
        if self.stdin_pending.fetch_add(len, Ordering::SeqCst) + len > MAX_PENDING_STDIN {
            self.stdin_pending.fetch_sub(len, Ordering::SeqCst);
            return Err("too much pending stdin data");
        }
        tx.send(data).map_err(|_| "stdin closed by the process")
    }

    pub fn close_stdin(&mut self) {
        self.stdin = None;
    }

    pub fn is_finished(&self) -> bool {
        self.monitor.as_ref().is_none_or(|m| m.is_finished())
    }

    pub fn join(&mut self) {
        if let Some(m) = self.monitor.take() {
            let _ = m.join();
        }
    }
}

fn monitor(
    mut child: Child,
    job: Arc<Job>,
    reason: Arc<AtomicU8>,
    timeout: Option<Duration>,
    pumps: [JoinHandle<()>; 2],
    stream_id: u32,
    out: SyncSender<Frame>,
) {
    let deadline = timeout.map(|t| Instant::now() + t);
    let status = loop {
        let wait = deadline
            .map(|d| d.saturating_duration_since(Instant::now()))
            .unwrap_or(Duration::from_secs(3600))
            .min(Duration::from_secs(3600));
        if win::wait_for_process(&child, wait) {
            break child.wait();
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            let _ = reason.compare_exchange(
                NO_REASON,
                ExitReason::TimedOut as u8,
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
            job.terminate(1);
        }
    };

    // Descendants may still hold the pipes: give them a short grace period,
    // then terminate the whole job so the pump threads see EOF.
    let grace = Instant::now() + PIPE_DRAIN_GRACE;
    while !pumps.iter().all(|p| p.is_finished()) {
        if Instant::now() >= grace {
            job.terminate(1);
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    for p in pumps {
        let _ = p.join();
    }

    let code = match &status {
        Ok(s) => s.code().unwrap_or(-1),
        Err(_) => -1,
    };
    let r = reason.load(Ordering::SeqCst);
    let reason = if r == NO_REASON {
        ExitReason::Exited
    } else {
        ExitReason::from_u8(r).unwrap_or(ExitReason::Killed)
    };
    let st = ExitStatus { code, reason };
    let _ = out.send(Frame::new(MessageType::Exit, stream_id, st.encode()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_reference() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }
}
