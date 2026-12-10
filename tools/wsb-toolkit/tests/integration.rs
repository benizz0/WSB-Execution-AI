//! End-to-end tests with two real processes on the host: the CLI (client)
//! and the agent started by `start --local`. They exercise the whole stack
//! (protocol, file transport, job objects, process pumps) but NOT the
//! Windows Sandbox mapped folders: see docs/benchmark.md for those results.
//!
//! WARNING: `--local` runs the commands on the host. The tests only run
//! harmless commands (echo, sort, ping 127.0.0.1, powershell output).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_wsb-toolkit");

/// `wsb-agent.exe`, built by `cargo test --workspace` next to `wsb-toolkit.exe`.
fn agent_bin() -> PathBuf {
    let p = std::path::Path::new(BIN).with_file_name("wsb-agent.exe");
    assert!(
        p.is_file(),
        "{} missing: run `cargo test --workspace` (or build wsb-agent first)",
        p.display()
    );
    p
}

struct Session {
    home: PathBuf,
    root: PathBuf,
    agent_pid: u32,
}

fn home_for(name: &str) -> PathBuf {
    let h = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("it-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&h);
    std::fs::create_dir_all(&h).unwrap();
    h
}

fn cmd(home: &Path) -> Command {
    let mut c = Command::new(BIN);
    c.env("WSB_BRIDGE_HOME", home).stdin(Stdio::null());
    c
}

impl Session {
    fn start(name: &str, extra: &[&str]) -> Self {
        agent_bin();
        let home = home_for(name);
        let out = cmd(&home)
            .args(["start", "--local", "--handshake-timeout", "20"])
            .args(extra)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "start failed: {stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let field = |p: &str| {
            stdout
                .lines()
                .find_map(|l| l.strip_prefix(p))
                .unwrap_or_else(|| panic!("no '{p}' in {stdout}"))
                .trim()
                .to_string()
        };
        let root = PathBuf::from(field("session:"));
        let agent_pid = field("agent: pid ")
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        Self {
            home,
            root,
            agent_pid,
        }
    }

    fn exec(&self, args: &[&str]) -> Output {
        wait_output(
            self.spawn_exec(args, Stdio::null()),
            Duration::from_secs(60),
        )
    }

    fn spawn_exec(&self, args: &[&str], stdin: Stdio) -> Child {
        cmd(&self.home)
            .arg("exec")
            .args(args)
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn agent_log(&self) -> String {
        String::from_utf8_lossy(
            &std::fs::read(self.root.join("rx").join("agent.log")).unwrap_or_default(),
        )
        .into_owned()
    }

    fn stop(&self) -> Output {
        cmd(&self.home).arg("stop").output().unwrap()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.stop();
        // Never leave a local agent behind, even if a test failed.
        let _ = Command::new("taskkill")
            .args(["/F", "/PID", &self.agent_pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Wait for a child with a watchdog so that a bug cannot hang the test run.
/// The pipes are drained by `wait_with_output` in a helper thread (a large
/// output would otherwise fill the pipe and block the child).
fn wait_output(child: Child, limit: Duration) -> Output {
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(limit) {
        Ok(o) => o.unwrap(),
        Err(_) => {
            let _ = Command::new("taskkill")
                .args(["/F", "/PID", &pid.to_string()])
                .status();
            panic!("process did not finish within {limit:?}");
        }
    }
}

fn code(o: &Output) -> i32 {
    o.status.code().unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).replace("\r\n", "\n")
}

#[test]
fn exec_exit_codes_and_separate_streams() {
    let s = Session::start("basic", &[]);

    let o = s.exec(&["echo out& echo err 1>&2"]);
    assert_eq!(code(&o), 0);
    assert_eq!(text(&o.stdout), "out\n");
    assert_eq!(text(&o.stderr), "err \n");

    assert_eq!(code(&s.exec(&["exit 42"])), 42);
    assert_eq!(code(&s.exec(&["--shell", "powershell", "exit 7"])), 7);

    let o = s.exec(&["--direct", "cmd.exe", "/c", "echo", "direct"]);
    assert_eq!(code(&o), 0);
    assert_eq!(text(&o.stdout), "direct\n");

    let o = s.exec(&["--direct", "this-program-does-not-exist.exe"]);
    assert_eq!(code(&o), 127, "{}", text(&o.stderr));

    let o = s.exec(&["--cwd", r"C:\Windows", "cd"]);
    assert_eq!(text(&o.stdout).trim().to_ascii_lowercase(), r"c:\windows");

    // Status works and reports the agent.
    let st = cmd(&s.home).arg("status").output().unwrap();
    assert!(st.status.success());
    assert!(text(&st.stdout).contains("local"));
}

#[test]
fn stdin_is_forwarded_and_closed() {
    let s = Session::start("stdin", &[]);
    let mut c = s.spawn_exec(&["--stdin", "sort"], Stdio::piped());
    {
        let mut i = c.stdin.take().unwrap();
        i.write_all(b"pear\r\napple\r\nfig\r\n").unwrap();
    } // EOF
    let o = wait_output(c, Duration::from_secs(60));
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "apple\nfig\npear\n");
}

#[test]
fn binary_output_is_preserved() {
    let s = Session::start("binary", &[]);
    let script =
        "$b=[byte[]](0..255);$o=[Console]::OpenStandardOutput();$o.Write($b,0,256);$o.Flush()";
    let o = s.exec(&["--raw-output", "--shell", "powershell", script]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert_eq!(o.stdout, (0..=255u8).collect::<Vec<_>>());

    // Large output (2 MiB) goes through many frames intact.
    let o = s.exec(&[
        "--shell",
        "powershell",
        "[Console]::Out.Write('x' * 2097152)",
    ]);
    assert_eq!(code(&o), 0);
    assert_eq!(o.stdout.len(), 2_097_152);
    assert!(o.stdout.iter().all(|&b| b == b'x'));
}

#[test]
fn concurrent_processes() {
    let s = Session::start("concurrent", &[]);
    let children: Vec<_> = (0..6)
        .map(|i| {
            let c = format!("ping -n 2 127.0.0.1 >nul & echo id={i}& exit {i}");
            s.spawn_exec(&[&c], Stdio::null())
        })
        .collect();
    for (i, c) in children.into_iter().enumerate() {
        let o = wait_output(c, Duration::from_secs(60));
        assert_eq!(code(&o), i as i32);
        assert_eq!(text(&o.stdout), format!("id={i}\n"));
    }
}

#[test]
fn remote_timeout() {
    let s = Session::start("timeout", &[]);
    let t = Instant::now();
    let o = s.exec(&["--timeout", "1", "ping -n 30 127.0.0.1 >nul"]);
    assert_eq!(code(&o), 124, "{}", text(&o.stderr));
    assert!(t.elapsed() < Duration::from_secs(15));
}

#[test]
fn agent_crash_is_detected() {
    let s = Session::start("agentcrash", &[]);
    let c = s.spawn_exec(&["ping -n 120 127.0.0.1 >nul"], Stdio::null());
    std::thread::sleep(Duration::from_secs(2));
    let k = Command::new("taskkill")
        .args(["/F", "/PID", &s.agent_pid.to_string()])
        .output()
        .unwrap();
    assert!(k.status.success());
    let t = Instant::now();
    let o = wait_output(c, Duration::from_secs(60));
    assert_eq!(code(&o), 125, "{}", text(&o.stderr));
    assert!(
        text(&o.stderr).contains("agent not responding"),
        "{}",
        text(&o.stderr)
    );
    eprintln!("agent loss detected after {:?}", t.elapsed());
}

#[test]
fn client_crash_kills_remote_process() {
    let s = Session::start("clientcrash", &["--client-timeout", "3"]);
    let mut c = s.spawn_exec(&["ping -n 120 127.0.0.1 >nul"], Stdio::null());
    std::thread::sleep(Duration::from_secs(2));
    c.kill().unwrap();
    let _ = c.wait();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !s.agent_log().contains("client lost") {
        assert!(Instant::now() < deadline, "agent log:\n{}", s.agent_log());
        std::thread::sleep(Duration::from_millis(200));
    }
    // The session is still usable afterwards.
    assert_eq!(code(&s.exec(&["exit 3"])), 3);
}

#[test]
fn transport_limit_stops_cleanly() {
    let s = Session::start("limit", &["--max-file-size", "65536"]);
    let o = s.exec(&[
        "--shell",
        "powershell",
        "[Console]::Out.Write('y' * 300000)",
    ]);
    assert_eq!(code(&o), 125, "{}", text(&o.stderr));
    assert!(text(&o.stderr).contains("limit"), "{}", text(&o.stderr));
    // Received data never exceeds the configured file size.
    assert!(o.stdout.len() < 65536);
}

#[test]
fn stop_cleans_up() {
    let s = Session::start("stop", &[]);
    assert_eq!(code(&s.exec(&["exit 0"])), 0);
    let o = s.stop();
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert!(!s.root.exists(), "session dir still present");
    assert!(!s.home.join("session.state").exists());
    let st = cmd(&s.home).arg("status").output().unwrap();
    assert_eq!(code(&st), 1);
    // The agent process is gone.
    let t = Instant::now();
    loop {
        let q = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {}", s.agent_pid), "/NH"])
            .output()
            .unwrap();
        if !text(&q.stdout).contains(&s.agent_pid.to_string()) {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(10), "agent still running");
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn library_cancellation_kills_remote_process() {
    use wsb_core::host::client::{self, HostChannel, StreamError, StreamOptions};
    use wsb_core::protocol::{ExecMode, ExecRequest};
    use wsb_core::transport::PollConfig;

    let s = Session::start("cancel", &[]);
    // Only this test reads the variable from the test process itself.
    unsafe { std::env::set_var("WSB_BRIDGE_HOME", &s.home) };
    let st = client::load_session().unwrap();
    let mut ch = HostChannel::open(st, PollConfig::default()).unwrap();
    let cancel = AtomicBool::new(false);
    let t = Instant::now();
    let r = std::thread::scope(|sc| {
        sc.spawn(|| {
            std::thread::sleep(Duration::from_millis(1500));
            cancel.store(true, Ordering::SeqCst);
        });
        client::run_stream(
            &mut ch,
            StreamOptions {
                request: ExecRequest {
                    mode: ExecMode::Cmd,
                    timeout_ms: 0,
                    cwd: None,
                    args: vec!["ping -n 120 127.0.0.1 >nul".into()],
                },
                stdin: None,
                cancel: Some(&cancel),
            },
            &mut |_, _| {},
        )
    });
    assert!(matches!(r, Err(StreamError::Cancelled)), "{r:?}");
    assert!(t.elapsed() < Duration::from_secs(20));
}

#[test]
fn sandbox_options_are_refused_in_local_mode() {
    let home = home_for("localopts");
    for extra in [
        &["--network"][..],
        &["--map-ro", env!("CARGO_MANIFEST_DIR")][..],
    ] {
        let o = cmd(&home)
            .args(["start", "--local"])
            .args(extra)
            .output()
            .unwrap();
        assert_eq!(code(&o), 1);
        assert!(
            text(&o.stderr).contains("need a sandbox"),
            "{}",
            text(&o.stderr)
        );
    }
    assert!(!home.join("session.state").exists());
}
