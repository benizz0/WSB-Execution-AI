//! Command line of the guest agent (no external parser on purpose).

use std::path::PathBuf;
use std::time::Duration;

use wsb_core::args::{Args, check_payload};
use wsb_core::diagnostics::{benchmark, fsprobe};
use wsb_core::transport::PollConfig;

use crate::guest;
use crate::guest::agent::{self, AgentConfig};
use crate::guest::desktop::{self as desktop_agent, DesktopConfig};
use crate::guest::{export, staged};

const USAGE: &str = r#"wsb-agent - guest agent of wsb-bridge (runs inside Windows Sandbox)

Started by the host (wsb-toolkit), not by hand.

  wsb-agent agent --tx FILE --rx FILE [--log FILE] [--poweroff-on-shutdown] ...
  wsb-agent desktop-agent --tx FILE --rx FILE [--log FILE] [--width N] [--detach] ...
  wsb-agent check-staged --path FILE --size BYTES --sha256 HEX
                                  check a file staged by `wsb-toolkit put`
  wsb-agent export-file --path FILE --out DIR --name NAME --max-size BYTES
                                  copy a file into DIR\NAME for `wsb-toolkit get`
  wsb-agent diag-guest --tx DIR --rx DIR
  wsb-agent bench-echo --in FILE --out FILE --poll-ms N
  wsb-agent --version
"#;

pub fn run(argv: Vec<String>) -> i32 {
    let mut a = Args::new(argv);
    let Some(cmd) = a.next() else {
        eprint!("{USAGE}");
        return 2;
    };
    let r: Result<i32, String> = match cmd.as_str() {
        "agent" => cmd_agent(&mut a),
        "desktop-agent" => cmd_desktop_agent(&mut a),
        "check-staged" => cmd_check_staged(&mut a),
        "export-file" => cmd_export_file(&mut a),
        "diag-guest" => cmd_diag_guest(&mut a),
        "bench-echo" => cmd_bench_echo(&mut a),
        "help" | "--help" | "-h" => {
            print!("{USAGE}");
            Ok(0)
        }
        "--version" | "version" => {
            println!(
                "wsb-agent {} (build {})",
                env!("CARGO_PKG_VERSION"),
                wsb_core::BUILD_ID
            );
            Ok(0)
        }
        other => Err(format!("unknown command {other:?} (see `wsb-agent help`)")),
    };
    match r {
        Ok(code) => code,
        Err(e) => {
            eprintln!("wsb-agent: {e}");
            1
        }
    }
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
    // Started detached by `wsb exec`: stderr goes nowhere, so the log file
    // is the only trace of a start that fails before the handshake (#50).
    if let Some(p) = &cfg.log_path {
        guest::init_log(p);
    }
    guest::log(&format!(
        "agent {} (build {}) starting",
        env!("CARGO_PKG_VERSION"),
        wsb_core::BUILD_ID
    ));
    agent::run(cfg).map(|_| 0).inspect_err(|e| {
        guest::log(&format!("agent stopped: {e}"));
    })
}

fn cmd_desktop_agent(a: &mut Args) -> Result<i32, String> {
    let all = a.remaining();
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
        wsb_core::win::spawn_detached_self("desktop-agent", &args)
            .map_err(|e| format!("cannot start the detached desktop agent: {e}"))?;
        return Ok(0);
    }
    desktop_agent::run(cfg).map(|_| 0)
}

fn cmd_check_staged(a: &mut Args) -> Result<i32, String> {
    let (mut path, mut size, mut sha) = (None, None, None);
    while let Some(f) = a.next() {
        match f.as_str() {
            "--path" => path = Some(PathBuf::from(a.value(&f)?)),
            "--size" => size = Some(a.num::<u64>(&f)?),
            "--sha256" => sha = Some(a.value(&f)?),
            other => return Err(format!("check-staged: unknown option {other}")),
        }
    }
    let line = staged::check(
        &path.ok_or("check-staged: --path is required")?,
        size.ok_or("check-staged: --size is required")?,
        &sha.ok_or("check-staged: --sha256 is required")?,
    )?;
    println!("{line}");
    Ok(0)
}

fn cmd_export_file(a: &mut Args) -> Result<i32, String> {
    let (mut path, mut out, mut name, mut max_size) = (None, None, None, None);
    while let Some(f) = a.next() {
        match f.as_str() {
            "--path" => path = Some(PathBuf::from(a.value(&f)?)),
            "--out" => out = Some(PathBuf::from(a.value(&f)?)),
            "--name" => name = Some(a.value(&f)?),
            "--max-size" => max_size = Some(a.num::<u64>(&f)?),
            other => return Err(format!("export-file: unknown option {other}")),
        }
    }
    let line = export::export(
        &path.ok_or("export-file: --path is required")?,
        &out.ok_or("export-file: --out is required")?,
        &name.ok_or("export-file: --name is required")?,
        max_size.ok_or("export-file: --max-size is required")?,
    )?;
    println!("{line}");
    Ok(0)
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
