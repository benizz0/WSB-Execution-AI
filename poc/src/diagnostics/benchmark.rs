//! `benchmark`: measure the transport through a running session.
//!
//! 1. Protocol level: Heartbeat ping-pong through the agent.
//! 2. Raw transport, for each polling interval: a `bench-echo` process is
//!    started *in the sandbox* through the bridge; the host exchanges
//!    length-prefixed messages with it over a dedicated pair of files and
//!    measures RTT, throughput, message rate, CPU and memory on both ends.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::{Stats, human_bytes};
use crate::host::client::{self, HostChannel, SessionMode, StreamOptions};
use crate::host::sandbox::{GUEST_AGENT_EXE, GUEST_RX_DIR, GUEST_TX_DIR};
use crate::protocol::{ExecMode, ExecRequest, ExitReason, MessageType};
use crate::transport::{
    FileReader, FileWriter, G2H_FORMAT, H2G_FORMAT, PollConfig, TransportError,
    create_transport_file,
};
use crate::win;

const BENCH_FILE_LIMIT: u64 = 256 << 20;
const TERMINATOR: u32 = u32::MAX;
const READY: u32 = 0;

#[derive(Debug, Clone)]
pub struct BenchOptions {
    pub intervals_ms: Vec<u64>,
    pub sizes: Vec<usize>,
    pub iterations: usize,
    pub idle_secs: u64,
    pub throughput_mib: usize,
    pub small_messages: usize,
}

impl Default for BenchOptions {
    fn default() -> Self {
        Self {
            intervals_ms: vec![1, 5, 10, 25, 50, 100],
            sizes: vec![1, 64, 256, 1024, 4096, 64 * 1024, 1024 * 1024],
            iterations: 50,
            idle_secs: 3,
            throughput_mib: 64,
            small_messages: 5000,
        }
    }
}

fn te(e: TransportError) -> String {
    e.to_string()
}

fn cpu_percent(cpu: Duration, wall: Duration) -> f64 {
    if wall.is_zero() {
        return 0.0;
    }
    cpu.as_secs_f64() / wall.as_secs_f64() * 100.0
}

fn pattern(size: usize, seed: usize) -> Vec<u8> {
    (0..size)
        .map(|i| ((i * 31 + seed * 7) % 251) as u8)
        .collect()
}

struct Link {
    w: FileWriter,
    r: FileReader,
}

impl Link {
    fn send(&mut self, payload: &[u8]) -> Result<(), String> {
        let mut msg = Vec::with_capacity(4 + payload.len());
        msg.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        msg.extend_from_slice(payload);
        self.w.write_all(&msg).map_err(te)
    }

    fn recv(&mut self, buf: &mut Vec<u8>, timeout: Duration) -> Result<u32, String> {
        let deadline = Some(Instant::now() + timeout);
        let mut h = [0u8; 4];
        self.r.read_exact(&mut h, deadline, None).map_err(te)?;
        let len = u32::from_le_bytes(h);
        if len == READY || len == TERMINATOR {
            return Ok(len);
        }
        if len as usize > 64 * 1024 * 1024 {
            return Err(format!("echo message too large: {len}"));
        }
        buf.resize(len as usize, 0);
        self.r.read_exact(buf, deadline, None).map_err(te)?;
        Ok(len)
    }
}

/// Guest side: `wsb-bridge bench-echo --in FILE --out FILE --poll-ms N`.
/// Echoes every message, prints CPU/memory statistics on exit.
pub fn run_echo(input: &Path, output: &Path, poll: PollConfig) -> Result<(), String> {
    let r = FileReader::open(input, H2G_FORMAT, poll, BENCH_FILE_LIMIT, true, None).map_err(te)?;
    let w =
        FileWriter::open(output, G2H_FORMAT, BENCH_FILE_LIMIT, false, false, None).map_err(te)?;
    let mut link = Link { w, r };
    link.w.write_all(&READY.to_le_bytes()).map_err(te)?;
    let t_idle = Instant::now();
    let cpu_idle0 = win::process_cpu_time();
    let mut buf = Vec::new();
    let mut first = None;
    let mut msgs = 0u64;
    loop {
        let n = link.recv(&mut buf, Duration::from_secs(300))?;
        if first.is_none() {
            first = Some((Instant::now(), win::process_cpu_time()));
        }
        if n == TERMINATOR {
            break;
        }
        link.send(&buf)?;
        msgs += 1;
    }
    let (t_first, cpu_first) = first.unwrap_or((Instant::now(), win::process_cpu_time()));
    let idle_wall = t_first - t_idle;
    let idle_cpu = cpu_first.saturating_sub(cpu_idle0);
    let active_wall = t_first.elapsed();
    let active_cpu = win::process_cpu_time().saturating_sub(cpu_first);
    let mem = win::process_memory();
    println!(
        "ECHO idle_cpu_pct={:.3} idle_wall_ms={} active_cpu_pct={:.2} active_wall_ms={} messages={} working_set={} peak_working_set={} private_bytes={}",
        cpu_percent(idle_cpu, idle_wall),
        idle_wall.as_millis(),
        cpu_percent(active_cpu, active_wall),
        active_wall.as_millis(),
        msgs,
        mem.working_set,
        mem.peak_working_set,
        mem.private_bytes
    );
    Ok(())
}

/// Exit reason, exit code and captured stdout of the remote echo process.
type EchoResult = Result<(Option<ExitReason>, i32, String), String>;

/// Start `bench-echo` through the bridge on its own stream, in a thread.
fn spawn_echo(
    state: client::SessionState,
    args: Vec<String>,
) -> std::thread::JoinHandle<EchoResult> {
    std::thread::spawn(move || {
        let mut ch = HostChannel::open(state, PollConfig::default())?;
        let mut out = Vec::new();
        let mut err = Vec::new();
        let r = client::run_stream(
            &mut ch,
            StreamOptions {
                request: ExecRequest {
                    mode: ExecMode::Direct,
                    timeout_ms: 0,
                    cwd: None,
                    args,
                },
                stdin: None,
                cancel: None,
            },
            &mut |t, d| {
                if t == MessageType::Stdout {
                    out.extend_from_slice(d)
                } else {
                    err.extend_from_slice(d)
                }
            },
        );
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out),
            String::from_utf8_lossy(&err)
        );
        match r {
            Ok(st) => Ok((Some(st.reason), st.code, text)),
            Err(e) => Err(format!("{e} {text}")),
        }
    })
}

fn echo_field(text: &str, key: &str) -> String {
    text.split_whitespace()
        .find_map(|kv| kv.strip_prefix(key).and_then(|v| v.strip_prefix('=')))
        .map(|v| {
            v.chars()
                .filter(|c| c.is_ascii_graphic())
                .take(32)
                .collect()
        })
        .unwrap_or_else(|| "?".into())
}

struct Paths {
    host_tx: PathBuf,
    host_rx: PathBuf,
    echo_exe: String,
    echo_in: String,
    echo_out: String,
}

fn bench_paths(st: &client::SessionState, name: &str) -> Paths {
    let layout = st.layout();
    let host_tx = layout.tx_dir().join(name);
    let host_rx = layout.rx_dir().join(name);
    if st.mode == SessionMode::Local {
        Paths {
            echo_exe: layout.agent_exe().to_string_lossy().into_owned(),
            echo_in: host_tx.to_string_lossy().into_owned(),
            echo_out: host_rx.to_string_lossy().into_owned(),
            host_tx,
            host_rx,
        }
    } else {
        Paths {
            echo_exe: GUEST_AGENT_EXE.into(),
            echo_in: format!(r"{GUEST_TX_DIR}\{name}"),
            echo_out: format!(r"{GUEST_RX_DIR}\{name}"),
            host_tx,
            host_rx,
        }
    }
}

fn bench_interval(
    st: &client::SessionState,
    opts: &BenchOptions,
    interval_ms: u64,
    report: &mut String,
) -> Result<(), String> {
    let poll = PollConfig::fixed(Duration::from_millis(interval_ms));
    let name = format!("bench-{interval_ms}ms-{}.bin", std::process::id());
    let p = bench_paths(st, &name);
    let _ = fs::remove_file(&p.host_tx);
    let _ = fs::remove_file(&p.host_rx);
    create_transport_file(&p.host_tx, H2G_FORMAT, BENCH_FILE_LIMIT).map_err(te)?;
    let rx_id = create_transport_file(&p.host_rx, G2H_FORMAT, BENCH_FILE_LIMIT).map_err(te)?;

    let echo = spawn_echo(
        st.clone(),
        vec![
            p.echo_exe.clone(),
            "bench-echo".into(),
            "--in".into(),
            p.echo_in.clone(),
            "--out".into(),
            p.echo_out.clone(),
            "--poll-ms".into(),
            interval_ms.to_string(),
        ],
    );
    let w = FileWriter::open(&p.host_tx, H2G_FORMAT, BENCH_FILE_LIMIT, false, false, None)
        .map_err(te)?;
    let r = FileReader::open(
        &p.host_rx,
        G2H_FORMAT,
        poll,
        BENCH_FILE_LIMIT,
        false,
        Some(rx_id),
    )
    .map_err(te)?;
    let mut link = Link { w, r };
    let mut buf = Vec::new();

    let run = (|| -> Result<(), String> {
        if link.recv(&mut buf, Duration::from_secs(60))? != READY {
            return Err("echo did not send READY".into());
        }
        // Idle: nothing is sent, the reader polls at the configured interval.
        let c0 = win::process_cpu_time();
        let t0 = Instant::now();
        let idle = link.r.read(
            &mut [0u8; 1],
            Some(t0 + Duration::from_secs(opts.idle_secs)),
            None,
        );
        if !matches!(idle, Err(TransportError::TimedOut)) {
            return Err("unexpected data while idle".into());
        }
        let host_idle = cpu_percent(win::process_cpu_time() - c0, t0.elapsed());
        report.push_str(&format!(
            "\n### Polling interval {interval_ms} ms (fixed, both ends)\n\nhost idle CPU: {host_idle:.3} % of one core\n\n| size | {} | host CPU % |\n|---|---|---|---|---|---|---|---|---|\n",
            Stats::HEADER
        ));

        for &size in &opts.sizes {
            let iters = if size >= 1024 * 1024 {
                (opts.iterations / 5).max(5)
            } else {
                opts.iterations
            };
            let mut samples = Vec::with_capacity(iters);
            let c0 = win::process_cpu_time();
            let t0 = Instant::now();
            for i in 0..iters + 2 {
                let msg = pattern(size, i);
                let t = Instant::now();
                link.send(&msg)?;
                link.recv(&mut buf, Duration::from_secs(60))?;
                if buf != msg {
                    return Err(format!("echo mismatch at size {size}"));
                }
                if i >= 2 {
                    samples.push(t.elapsed());
                }
            }
            let cpu = cpu_percent(win::process_cpu_time() - c0, t0.elapsed());
            let s = Stats::from_durations(&samples);
            report.push_str(&format!(
                "| {} | {} | {cpu:.1} |\n",
                human_bytes(size as u64),
                s.row()
            ));
            print!(".");
            let _ = std::io::stdout().flush();
        }

        // Pipelined throughput: a writer thread pushes while we read echoes.
        let chunk = 64 * 1024;
        let count = opts.throughput_mib * 1024 * 1024 / chunk;
        let (tp, rate) = std::thread::scope(|s| -> Result<(f64, f64), String> {
            let (done_tx, done_rx) = mpsc::channel::<()>();
            let Link { w, r } = &mut link;
            let t0 = Instant::now();
            let writer = s.spawn(move || -> Result<(), String> {
                let msg = pattern(chunk, 1);
                let mut framed = (chunk as u32).to_le_bytes().to_vec();
                framed.extend_from_slice(&msg);
                for _ in 0..count {
                    w.write_all(&framed).map_err(te)?;
                }
                let _ = done_tx.send(());
                Ok(())
            });
            let mut l = vec![0u8; chunk];
            let mut h = [0u8; 4];
            for _ in 0..count {
                let d = Some(Instant::now() + Duration::from_secs(60));
                r.read_exact(&mut h, d, None).map_err(te)?;
                r.read_exact(&mut l, d, None).map_err(te)?;
            }
            let el = t0.elapsed();
            writer.join().map_err(|_| "writer panicked")??;
            let _ = done_rx.recv();
            let bytes = (count * chunk) as f64;
            Ok((
                bytes / el.as_secs_f64() / (1024.0 * 1024.0),
                count as f64 / el.as_secs_f64(),
            ))
        })?;
        // Pipelined small messages.
        let small = opts.small_messages;
        let t0 = Instant::now();
        let mut batch = Vec::new();
        for _ in 0..small {
            batch.extend_from_slice(&64u32.to_le_bytes());
            batch.extend_from_slice(&[0x5A; 64]);
        }
        link.w.write_all(&batch).map_err(te)?;
        for _ in 0..small {
            link.recv(&mut buf, Duration::from_secs(60))?;
        }
        let small_rate = small as f64 / t0.elapsed().as_secs_f64();
        report.push_str(&format!(
            "\npipelined echo, 64 KiB messages ({} MiB): {tp:.1} MiB/s echoed ({rate:.0} msg/s)\n",
            opts.throughput_mib
        ));
        report.push_str(&format!(
            "pipelined echo, {small} x 64 B messages written in one batch: {small_rate:.0} msg/s\n"
        ));
        link.w.write_all(&TERMINATOR.to_le_bytes()).map_err(te)?;
        Ok(())
    })();

    if run.is_err() {
        let _ = link.w.write_all(&TERMINATOR.to_le_bytes());
    }
    let echo_res = echo
        .join()
        .map_err(|_| "echo thread panicked".to_string())?;
    drop(link);
    let _ = fs::remove_file(&p.host_tx);
    let _ = fs::remove_file(&p.host_rx);
    run?;
    let (reason, code, text) = echo_res?;
    if reason != Some(ExitReason::Exited) || code != 0 {
        return Err(format!(
            "bench-echo failed ({reason:?}, code {code}): {text}"
        ));
    }
    report.push_str(&format!(
        "guest echo process: idle CPU {} % (over {} ms), active CPU {} %, peak working set {} B, private {} B\n",
        echo_field(&text, "idle_cpu_pct"),
        echo_field(&text, "idle_wall_ms"),
        echo_field(&text, "active_cpu_pct"),
        echo_field(&text, "peak_working_set"),
        echo_field(&text, "private_bytes"),
    ));
    Ok(())
}

pub fn run(opts: BenchOptions) -> Result<(), String> {
    let st = client::load_session()?;
    let env = if st.mode.is_sandbox() {
        "WINDOWS SANDBOX: measured between the host and a process inside the sandbox"
    } else {
        "HOST-ONLY: local loopback session, NOT representative of Windows Sandbox"
    };
    let mut report = format!(
        "# wsb-bridge benchmark\n\nenvironment: {env}\nagent: {}\n",
        st.agent_info
            .chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
    );
    println!("environment: {env}");

    // 1. Protocol-level round trips through the agent.
    let mut ch = HostChannel::open(st.clone(), PollConfig::default())?;
    let sid = ch.alloc_stream()?;
    report.push_str(&format!(
        "\n## Heartbeat round trip through the agent (host poll adaptive 1-20 ms, agent poll as configured at start)\n\n| payload | {} |\n|---|---|---|---|---|---|---|---|\n",
        Stats::HEADER
    ));
    for size in [0usize, 64, 1024, 64 * 1024] {
        let payload = pattern(size, 3);
        let mut v = Vec::new();
        for i in 0..opts.iterations + 2 {
            let rtt = client::ping_on(&mut ch, sid, &payload, Duration::from_secs(30))?;
            if i >= 2 {
                v.push(rtt);
            }
        }
        report.push_str(&format!(
            "| {} | {} |\n",
            human_bytes(size as u64),
            Stats::from_durations(&v).row()
        ));
    }
    ch.save_checkpoint();
    drop(ch);

    // 2. Raw transport matrix.
    report.push_str(
        "\n## Raw file transport (bench-echo process, round trip host -> guest -> host)\n",
    );
    for &iv in &opts.intervals_ms {
        print!("interval {iv} ms ");
        let _ = std::io::stdout().flush();
        bench_interval(&st, &opts, iv, &mut report)?;
        println!(" done");
    }
    let mem = win::process_memory();
    report.push_str(&format!(
        "\nhost benchmark process: peak working set {} B, private {} B\n",
        mem.peak_working_set, mem.private_bytes
    ));
    println!("\n{report}");
    if let Ok(home) = crate::host::sandbox::home_dir() {
        let path = home.join(format!(
            "benchmark-{}.md",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        ));
        if File::create(&path)
            .and_then(|mut f| f.write_all(report.as_bytes()))
            .is_ok()
        {
            println!("report written to {}", path.display());
        }
    }
    Ok(())
}
