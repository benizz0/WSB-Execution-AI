//! Command line parsing and dispatch (no external parser on purpose).

use std::path::PathBuf;
use std::time::Duration;

use crate::diagnostics::{benchmark, fsprobe};
use crate::guest::agent::{self, AgentConfig};
use crate::guest::desktop::{self as desktop_agent, DesktopConfig};
use crate::host::client::{self, ExecCliOptions, SessionMode, StartOptions};
use crate::host::desktop;
use crate::protocol::desktop::{DesktopRequest, ImageFormat, MouseButton, parse_key_combo};
use crate::protocol::{ABSOLUTE_MAX_PAYLOAD, ExecMode, ExecRequest};
use crate::transport::PollConfig;

const USAGE: &str = r#"wsb-bridge - drive Windows Sandbox through shared files (no network)

HOST COMMANDS
  wsb-bridge start [options]          create a session, start the sandbox and the agent
      --manual                        generate a .wsb file and open it with WindowsSandbox.exe
                                      (agent started by LogonCommand) instead of using wsb.exe
      --no-launch                     with --manual: only print the .wsb path
      --local                         TESTING ONLY: run the agent on the host (no isolation!)
      --poll-min-ms N / --poll-max-ms N   agent adaptive polling bounds (default 1 / 20)
      --max-file-size BYTES           transport file size limit (default 268435456)
      --max-payload BYTES             maximum frame payload (default 1048576)
      --handshake-timeout SECS        wait for the agent (default 120, 600 with --manual)
      --client-timeout SECS           kill remote processes of a vanished client (default 30)
      --map-ro HOST_DIR               expose a host folder read-only as C:\bridge\in\<name>
                                      (repeatable, at most 16)
      --network                       enable networking in the sandbox (disabled by default)
      --desktop                       also start the desktop agent (screen capture, mouse,
                                      keyboard) in the sandbox user session
      --desktop-width N               logical screen width for screenshots and coordinates
                                      (default 1280, never above the real width)
      --desktop-max-file-size BYTES   desktop transport size limit (default 1073741824)
  wsb-bridge status                   show the session and ping the agent
  wsb-bridge exec [options] COMMAND   run a command in the sandbox (cmd.exe by default)
      --shell cmd|powershell          interpreter for COMMAND
      --direct PROGRAM [ARGS...]      no interpreter, arguments passed verbatim
      --timeout SECS                  kill the remote process tree after SECS
      --cwd DIR                       working directory inside the sandbox
      --stdin                         forward this process's stdin to the remote process
      --raw-output                    never neutralize control characters on a terminal
  wsb-bridge benchmark [options]      measure the transport through the running session
      --intervals 1,5,10,25,50,100    polling intervals (ms)
      --sizes 1,64,256,1024,4096,65536,1048576
      --iterations N                  round trips per size (default 50)
      --quick                         intervals 1,10,50; 20 iterations; 16 MiB throughput
  wsb-bridge desktop COMMAND          drive the sandbox desktop (session started with --desktop);
                                      X Y are logical coordinates (same space as screenshots)
      info                            screen sizes, cursor, input desktop, foreground window
      screenshot [-o FILE] [--format png|jpeg] [--quality 1-100]
      move X Y
      click X Y [--button left|right|middle] [--double|--triple]
      drag X1 Y1 X2 Y2 [--button left|right|middle]
      scroll X Y AMOUNT [--horizontal]  AMOUNT notches, positive = down (or right)
      type TEXT... | type --stdin     Unicode text (newline = Enter, tab = Tab)
      key COMBO                       e.g. enter, ctrl+a, alt+f4, win+r, ctrl+shift+esc, 0x2C
      windows                         visible top-level windows (handle, pid, position, title)
      activate TITLE|0xHANDLE         bring a window to the foreground
      reconnect                       reopen the remote desktop client after a disconnection
      show | hide                     show or hide the remote desktop client window
  wsb-bridge stop                     stop the agent and the sandbox, delete the session
  wsb-bridge diag fs [--local] [--keep]   phase-1 probe of mapped-folder semantics

GUEST COMMANDS (run inside the sandbox)
  wsb-bridge agent --tx FILE --rx FILE [--log FILE] [--poweroff-on-shutdown] ...
  wsb-bridge desktop-agent --tx FILE --rx FILE [--log FILE] [--width N] [--detach] ...
  wsb-bridge diag-guest --tx DIR --rx DIR
  wsb-bridge bench-echo --in FILE --out FILE --poll-ms N

EXIT CODES (exec)
  remote exit code, 124 timeout, 125 bridge error, 127 spawn failure, 130 cancelled
"#;

struct Args {
    v: Vec<String>,
    i: usize,
}

impl Args {
    fn next(&mut self) -> Option<String> {
        let a = self.v.get(self.i).cloned();
        self.i += 1;
        a
    }

    fn peek(&self) -> Option<&str> {
        self.v.get(self.i).map(String::as_str)
    }

    fn value(&mut self, flag: &str) -> Result<String, String> {
        self.next()
            .ok_or_else(|| format!("{flag} requires a value"))
    }

    fn num<T: std::str::FromStr>(&mut self, flag: &str) -> Result<T, String> {
        let v = self.value(flag)?;
        v.parse()
            .map_err(|_| format!("invalid value for {flag}: {v}"))
    }

    fn rest(&mut self) -> Vec<String> {
        let r = self.v[self.i.min(self.v.len())..].to_vec();
        self.i = self.v.len();
        r
    }
}

fn list<T: std::str::FromStr>(s: &str, flag: &str) -> Result<Vec<T>, String> {
    s.split(',')
        .map(|x| {
            x.trim()
                .parse()
                .map_err(|_| format!("invalid value in {flag}: {x}"))
        })
        .collect()
}

pub fn run(argv: Vec<String>) -> i32 {
    let mut a = Args { v: argv, i: 0 };
    let Some(cmd) = a.next() else {
        eprint!("{USAGE}");
        return 2;
    };
    let r: Result<i32, String> = match cmd.as_str() {
        "start" => cmd_start(&mut a),
        "status" => client::status().map(|ok| if ok { 0 } else { 1 }),
        "exec" => cmd_exec(&mut a),
        "stop" => client::stop().map(|_| 0),
        "benchmark" => cmd_benchmark(&mut a),
        "agent" => cmd_agent(&mut a),
        "desktop" => cmd_desktop(&mut a),
        "desktop-agent" => cmd_desktop_agent(&mut a),
        "diag" => cmd_diag(&mut a),
        "diag-guest" => cmd_diag_guest(&mut a),
        "bench-echo" => cmd_bench_echo(&mut a),
        "help" | "--help" | "-h" => {
            print!("{USAGE}");
            Ok(0)
        }
        "--version" | "version" => {
            println!("wsb-bridge {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        other => Err(format!("unknown command {other:?} (see `wsb-bridge help`)")),
    };
    match r {
        Ok(code) => code,
        Err(e) => {
            eprintln!("wsb-bridge: {e}");
            if cmd == "exec" {
                client::EXIT_BRIDGE_ERROR
            } else {
                1
            }
        }
    }
}

fn check_payload(v: u32) -> Result<u32, String> {
    if !(1024..=ABSOLUTE_MAX_PAYLOAD).contains(&v) {
        return Err(format!(
            "--max-payload must be within 1024..={ABSOLUTE_MAX_PAYLOAD}"
        ));
    }
    Ok(v)
}

fn cmd_start(a: &mut Args) -> Result<i32, String> {
    let mut o = StartOptions::default();
    let mut handshake = None;
    let (mut pmin, mut pmax) = (
        o.agent_poll.min.as_millis() as u64,
        o.agent_poll.max.as_millis() as u64,
    );
    while let Some(f) = a.next() {
        match f.as_str() {
            "--manual" => o.mode = SessionMode::Manual,
            "--local" => o.mode = SessionMode::Local,
            "--no-launch" => o.launch = false,
            "--poll-min-ms" => pmin = a.num(&f)?,
            "--poll-max-ms" => pmax = a.num(&f)?,
            "--max-file-size" => o.max_file_size = a.num(&f)?,
            "--max-payload" => o.max_payload = check_payload(a.num(&f)?)?,
            "--handshake-timeout" => handshake = Some(a.num::<u64>(&f)?),
            "--client-timeout" => o.client_timeout = Duration::from_secs(a.num(&f)?),
            "--network" => o.network = true,
            "--map-ro" => o.map_ro.push(PathBuf::from(a.value(&f)?)),
            "--desktop" => o.desktop = true,
            "--desktop-width" => o.desktop_width = a.num(&f)?,
            "--desktop-max-file-size" => o.desktop_max_file_size = a.num(&f)?,
            other => return Err(format!("start: unknown option {other}")),
        }
    }
    if o.max_file_size < 64 * 1024 {
        return Err("--max-file-size must be at least 65536".into());
    }
    if !(320..=8192).contains(&o.desktop_width) {
        return Err("--desktop-width must be within 320..=8192".into());
    }
    if o.desktop_max_file_size < 16 * 1024 * 1024 {
        return Err("--desktop-max-file-size must be at least 16777216".into());
    }
    o.agent_poll = PollConfig::adaptive(Duration::from_millis(pmin), Duration::from_millis(pmax));
    o.handshake_timeout = Duration::from_secs(handshake.unwrap_or(match o.mode {
        SessionMode::Manual => 600,
        _ => 120,
    }));
    client::start(o).map(|_| 0)
}

fn cmd_exec(a: &mut Args) -> Result<i32, String> {
    let mut mode = ExecMode::Cmd;
    let mut timeout_ms = 0u32;
    let mut cwd = None;
    let (mut forward_stdin, mut raw_output) = (false, false);
    while let Some(f) = a.peek() {
        match f {
            "--shell" => {
                a.next();
                mode = match a.value("--shell")?.to_ascii_lowercase().as_str() {
                    "cmd" => ExecMode::Cmd,
                    "powershell" | "pwsh" | "ps" => ExecMode::PowerShell,
                    s => return Err(format!("unknown shell {s:?} (cmd or powershell)")),
                };
            }
            "--direct" => {
                a.next();
                mode = ExecMode::Direct;
            }
            "--timeout" => {
                a.next();
                let s: u64 = a.num("--timeout")?;
                if s == 0 || s > u32::MAX as u64 / 1000 {
                    return Err("--timeout must be between 1 and 4294967 seconds".into());
                }
                timeout_ms = (s * 1000) as u32;
            }
            "--cwd" => {
                a.next();
                cwd = Some(a.value("--cwd")?);
            }
            "--stdin" => {
                a.next();
                forward_stdin = true;
            }
            "--raw-output" => {
                a.next();
                raw_output = true;
            }
            "--" => {
                a.next();
                break;
            }
            _ => break,
        }
    }
    let rest = a.rest();
    if rest.is_empty() {
        return Err("exec: missing command".into());
    }
    let args = match mode {
        ExecMode::Direct => rest,
        _ => vec![rest.join(" ")],
    };
    let request = ExecRequest {
        mode,
        timeout_ms,
        cwd,
        args,
    };
    // Validate locally exactly like the agent will.
    ExecRequest::decode(&request.encode()).map_err(|e| format!("exec: {e}"))?;
    Ok(client::exec(ExecCliOptions {
        request,
        forward_stdin,
        raw_output,
    }))
}

fn cmd_benchmark(a: &mut Args) -> Result<i32, String> {
    let mut o = benchmark::BenchOptions::default();
    while let Some(f) = a.next() {
        match f.as_str() {
            "--intervals" => o.intervals_ms = list(&a.value(&f)?, &f)?,
            "--sizes" => o.sizes = list(&a.value(&f)?, &f)?,
            "--iterations" => o.iterations = a.num(&f)?,
            "--quick" => {
                o.intervals_ms = vec![1, 10, 50];
                o.iterations = 20;
                o.throughput_mib = 16;
                o.small_messages = 2000;
            }
            other => return Err(format!("benchmark: unknown option {other}")),
        }
    }
    if o.iterations == 0 || o.sizes.iter().any(|&s| s == 0 || s > 16 * 1024 * 1024) {
        return Err("benchmark: iterations must be > 0 and sizes within 1..=16 MiB".into());
    }
    benchmark::run(o).map(|_| 0)
}

fn cmd_agent(a: &mut Args) -> Result<i32, String> {
    let (mut tx, mut rx, mut log) = (None, None, None);
    let mut cfg = AgentConfig::new(PathBuf::new(), PathBuf::new());
    let (mut pmin, mut pmax) = (
        cfg.poll.min.as_millis() as u64,
        cfg.poll.max.as_millis() as u64,
    );
    while let Some(f) = a.next() {
        match f.as_str() {
            "--tx" => tx = Some(PathBuf::from(a.value(&f)?)),
            "--rx" => rx = Some(PathBuf::from(a.value(&f)?)),
            "--log" => log = Some(PathBuf::from(a.value(&f)?)),
            "--poll-min-ms" => pmin = a.num(&f)?,
            "--poll-max-ms" => pmax = a.num(&f)?,
            "--max-file-size" => cfg.max_file_size = a.num(&f)?,
            "--max-payload" => cfg.max_payload = check_payload(a.num(&f)?)?,
            "--max-processes" => cfg.max_processes = a.num(&f)?,
            "--client-timeout" => cfg.client_timeout = Duration::from_secs(a.num(&f)?),
            "--poweroff-on-shutdown" => cfg.poweroff_on_shutdown = true,
            "--flush" => cfg.flush_each_write = true,
            "--buffered-reads" => cfg.unbuffered_reads = false,
            other => return Err(format!("agent: unknown option {other}")),
        }
    }
    cfg.tx_path = tx.ok_or("agent: --tx is required")?;
    cfg.rx_path = rx.ok_or("agent: --rx is required")?;
    cfg.log_path = log;
    cfg.poll = PollConfig::adaptive(Duration::from_millis(pmin), Duration::from_millis(pmax));
    agent::run(cfg).map(|_| 0)
}

fn coords(a: &mut Args, cmd: &str, n: usize) -> Result<Vec<i32>, String> {
    (0..n)
        .map(|_| {
            let v = a
                .next()
                .ok_or_else(|| format!("desktop {cmd}: missing coordinate"))?;
            v.parse()
                .map_err(|_| format!("desktop {cmd}: invalid coordinate {v:?}"))
        })
        .collect()
}

fn button(a: &mut Args) -> Result<MouseButton, String> {
    let v = a.value("--button")?;
    MouseButton::parse(&v).ok_or_else(|| format!("unknown button {v:?} (left, right, middle)"))
}

fn no_more(a: &mut Args, cmd: &str) -> Result<(), String> {
    match a.next() {
        Some(x) => Err(format!("desktop {cmd}: unexpected argument {x:?}")),
        None => Ok(()),
    }
}

fn cmd_desktop(a: &mut Args) -> Result<i32, String> {
    let cmd = a
        .next()
        .ok_or("usage: wsb-bridge desktop COMMAND (see `wsb-bridge help`)")?;
    let req = match cmd.as_str() {
        "screenshot" => {
            let mut o = desktop::ScreenshotOptions {
                output: None,
                format: ImageFormat::Png,
                quality: 80,
            };
            while let Some(f) = a.next() {
                match f.as_str() {
                    "-o" | "--output" => o.output = Some(PathBuf::from(a.value(&f)?)),
                    "--format" => {
                        o.format = match a.value(&f)?.to_ascii_lowercase().as_str() {
                            "png" => ImageFormat::Png,
                            "jpeg" | "jpg" => ImageFormat::Jpeg,
                            v => return Err(format!("unknown format {v:?} (png or jpeg)")),
                        }
                    }
                    "--quality" => {
                        o.quality = a.num(&f)?;
                        if !(1..=100).contains(&o.quality) {
                            return Err("--quality must be within 1..=100".into());
                        }
                    }
                    other => return Err(format!("desktop screenshot: unknown option {other}")),
                }
            }
            return desktop::screenshot(o).map(|_| 0);
        }
        "reconnect" => {
            no_more(a, &cmd)?;
            return desktop::reconnect().map(|_| 0);
        }
        "show" | "hide" => {
            no_more(a, &cmd)?;
            return desktop::set_client_visible(cmd == "show").map(|_| 0);
        }
        "info" => DesktopRequest::Info,
        "windows" => DesktopRequest::Windows,
        "move" => {
            let c = coords(a, &cmd, 2)?;
            DesktopRequest::Move { x: c[0], y: c[1] }
        }
        "click" => {
            let c = coords(a, &cmd, 2)?;
            let (mut b, mut count) = (MouseButton::Left, 1u8);
            while let Some(f) = a.next() {
                match f.as_str() {
                    "--button" => b = button(a)?,
                    "--double" => count = 2,
                    "--triple" => count = 3,
                    other => return Err(format!("desktop click: unknown option {other}")),
                }
            }
            DesktopRequest::Click {
                x: c[0],
                y: c[1],
                button: b,
                count,
            }
        }
        "drag" => {
            let c = coords(a, &cmd, 4)?;
            let mut b = MouseButton::Left;
            while let Some(f) = a.next() {
                match f.as_str() {
                    "--button" => b = button(a)?,
                    other => return Err(format!("desktop drag: unknown option {other}")),
                }
            }
            DesktopRequest::Drag {
                from: (c[0], c[1]),
                to: (c[2], c[3]),
                button: b,
            }
        }
        "scroll" => {
            let c = coords(a, &cmd, 3)?;
            let mut horizontal = false;
            while let Some(f) = a.next() {
                match f.as_str() {
                    "--horizontal" => horizontal = true,
                    other => return Err(format!("desktop scroll: unknown option {other}")),
                }
            }
            DesktopRequest::Scroll {
                x: c[0],
                y: c[1],
                amount: c[2],
                horizontal,
            }
        }
        "type" => {
            let rest = a.rest();
            let text = if rest.len() == 1 && rest[0] == "--stdin" {
                desktop::read_stdin_text()?
            } else {
                rest.join(" ")
            };
            DesktopRequest::Type(text)
        }
        "key" => {
            let combo = a.value("desktop key")?;
            no_more(a, &cmd)?;
            DesktopRequest::Key(parse_key_combo(&combo)?)
        }
        "activate" => {
            let q = a.rest().join(" ");
            DesktopRequest::Activate(q)
        }
        other => return Err(format!("unknown desktop command {other:?}")),
    };
    // Validate locally exactly like the agent will.
    DesktopRequest::decode(&req.encode()).map_err(|e| format!("desktop {cmd}: {e}"))?;
    desktop::simple(req).map(|_| 0)
}

fn cmd_desktop_agent(a: &mut Args) -> Result<i32, String> {
    let all = a.v[a.i.min(a.v.len())..].to_vec();
    let (mut tx, mut rx, mut log, mut detach) = (None, None, None, false);
    let mut cfg = DesktopConfig::new(PathBuf::new(), PathBuf::new());
    let (mut pmin, mut pmax) = (
        cfg.poll.min.as_millis() as u64,
        cfg.poll.max.as_millis() as u64,
    );
    while let Some(f) = a.next() {
        match f.as_str() {
            "--tx" => tx = Some(PathBuf::from(a.value(&f)?)),
            "--rx" => rx = Some(PathBuf::from(a.value(&f)?)),
            "--log" => log = Some(PathBuf::from(a.value(&f)?)),
            "--width" => cfg.width = a.num(&f)?,
            "--poll-min-ms" => pmin = a.num(&f)?,
            "--poll-max-ms" => pmax = a.num(&f)?,
            "--max-file-size" => cfg.max_file_size = a.num(&f)?,
            "--max-payload" => cfg.max_payload = check_payload(a.num(&f)?)?,
            "--buffered-reads" => cfg.unbuffered_reads = false,
            "--detach" => detach = true,
            other => return Err(format!("desktop-agent: unknown option {other}")),
        }
    }
    cfg.tx_path = tx.ok_or("desktop-agent: --tx is required")?;
    cfg.rx_path = rx.ok_or("desktop-agent: --rx is required")?;
    cfg.log_path = log;
    if !(320..=8192).contains(&cfg.width) {
        return Err("desktop-agent: --width must be within 320..=8192".into());
    }
    cfg.poll = PollConfig::adaptive(Duration::from_millis(pmin), Duration::from_millis(pmax));
    if detach {
        // `wsb exec` waits for the process it starts: re-launch without a
        // console and return at once.
        let args: Vec<String> = all.into_iter().filter(|x| x != "--detach").collect();
        crate::win::spawn_detached_self("desktop-agent", &args)
            .map_err(|e| format!("cannot start the detached desktop agent: {e}"))?;
        return Ok(0);
    }
    desktop_agent::run(cfg).map(|_| 0)
}

fn cmd_diag(a: &mut Args) -> Result<i32, String> {
    match a.next().as_deref() {
        Some("fs") => {
            let (mut local, mut keep) = (false, false);
            while let Some(f) = a.next() {
                match f.as_str() {
                    "--local" => local = true,
                    "--keep" => keep = true,
                    other => return Err(format!("diag fs: unknown option {other}")),
                }
            }
            fsprobe::run_host(local, keep).map(|_| 0)
        }
        _ => Err("usage: wsb-bridge diag fs [--local] [--keep]".into()),
    }
}

fn cmd_diag_guest(a: &mut Args) -> Result<i32, String> {
    let (mut tx, mut rx) = (None, None);
    while let Some(f) = a.next() {
        match f.as_str() {
            "--tx" => tx = Some(PathBuf::from(a.value(&f)?)),
            "--rx" => rx = Some(PathBuf::from(a.value(&f)?)),
            other => return Err(format!("diag-guest: unknown option {other}")),
        }
    }
    fsprobe::run_guest(tx.ok_or("--tx required")?, rx.ok_or("--rx required")?).map(|_| 0)
}

fn cmd_bench_echo(a: &mut Args) -> Result<i32, String> {
    let (mut input, mut output, mut poll) = (None, None, 1u64);
    while let Some(f) = a.next() {
        match f.as_str() {
            "--in" => input = Some(PathBuf::from(a.value(&f)?)),
            "--out" => output = Some(PathBuf::from(a.value(&f)?)),
            "--poll-ms" => poll = a.num(&f)?,
            other => return Err(format!("bench-echo: unknown option {other}")),
        }
    }
    benchmark::run_echo(
        &input.ok_or("--in required")?,
        &output.ok_or("--out required")?,
        PollConfig::fixed(Duration::from_millis(poll)),
    )
    .map(|_| 0)
}
