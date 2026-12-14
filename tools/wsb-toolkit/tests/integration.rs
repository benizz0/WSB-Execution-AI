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
    guard_pid: u32,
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
        // CI disks may have less than the 10 GiB default free: the
        // threshold has its own tests below.
        let out = cmd(&home)
            .args(["start", "--local", "--handshake-timeout", "20"])
            .args(["--min-free-space", "1048576"])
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
        let guard_pid = field("disk guard: pid ")
            .split(',')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        Self {
            home,
            root,
            agent_pid,
            guard_pid,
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
        // Never leave a local agent or a guard behind, even if a test failed.
        for pid in [self.agent_pid, self.guard_pid] {
            let _ = Command::new("taskkill")
                .args(["/F", "/PID", &pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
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

fn process_running(pid: u32) -> bool {
    let q = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .output()
        .unwrap();
    text(&q.stdout).contains(&pid.to_string())
}

fn wait_gone(pid: u32, what: &str) {
    let t = Instant::now();
    while process_running(pid) {
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "{what} still running"
        );
        std::thread::sleep(Duration::from_millis(200));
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

/// Transport files of the session in `tx` and `rx` (`stream.bin`,
/// `stream.N.bin`).
fn segment_files(root: &Path) -> Vec<String> {
    let mut v = Vec::new();
    for d in ["tx", "rx"] {
        for e in std::fs::read_dir(root.join(d)).unwrap() {
            let name = e.unwrap().file_name().to_string_lossy().into_owned();
            if name.starts_with("stream.") && name.ends_with(".bin") {
                v.push(format!("{d}\\{name}"));
            }
        }
    }
    v
}

fn count(log: &str, what: &str) -> usize {
    log.matches(what).count()
}

#[test]
fn large_output_rotates_transport_segments() {
    // 64 KiB files: 300 000 bytes of output need several segments.
    let s = Session::start("rotate", &["--max-file-size", "65536"]);
    let o = s.exec(&[
        "--shell",
        "powershell",
        "[Console]::Out.Write('y' * 300000)",
    ]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert_eq!(o.stdout.len(), 300_000);
    assert!(o.stdout.iter().all(|&b| b == b'y'));
    // The session goes on in the last segment.
    assert_eq!(code(&s.exec(&["exit 4"])), 4);
    let st = cmd(&s.home).arg("status").output().unwrap();
    assert_eq!(code(&st), 0, "{}", text(&st.stderr));
    let segment: u64 = text(&st.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("transport: segment "))
        .and_then(|l| l.split(',').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("no segment in {}", text(&st.stdout)));
    assert!(segment >= 4, "segment {segment}");
    // Both directions went through every segment, in order, from 1 (the
    // agent logs the last switch right after the status read it).
    let deadline = Instant::now() + Duration::from_secs(10);
    let wanted = |n: u64| {
        [
            format!("guest-to-host switched to segment {n}\n"),
            format!("host-to-guest switched to segment {n}\n"),
        ]
    };
    while !wanted(segment).iter().all(|w| s.agent_log().contains(w)) {
        assert!(Instant::now() < deadline, "{}", s.agent_log());
        std::thread::sleep(Duration::from_millis(100));
    }
    let log = s.agent_log();
    for n in 1..=segment {
        for w in wanted(n) {
            assert_eq!(count(&log, &w), 1, "{w}{log}");
        }
    }
    assert!(
        !log.contains(&format!("switched to segment {}\n", segment + 1)),
        "{log}"
    );
    // Left segments are deleted: the current pair, and at most the one
    // just left (deleted when a reader passes its end).
    let files = segment_files(&s.root);
    assert!(files.len() <= 4, "{files:?}");
    assert!(!files.iter().any(|f| f == "rx\\stream.bin"), "{files:?}");
}

#[test]
fn large_input_rotates_host_to_guest_segments() {
    let s = Session::start("rotate-in", &["--max-file-size", "65536"]);
    let mut c = s.spawn_exec(
        &[
            "--stdin",
            "--shell",
            "powershell",
            "$n=0; while(($l=[Console]::In.ReadLine()) -ne $null){$n+=$l.Length}; $n",
        ],
        Stdio::piped(),
    );
    let input = std::thread::spawn({
        let mut i = c.stdin.take().unwrap();
        move || {
            let line = format!("{}\r\n", "z".repeat(998));
            for _ in 0..300 {
                i.write_all(line.as_bytes()).unwrap();
            }
        }
    });
    let o = wait_output(c, Duration::from_secs(120));
    input.join().unwrap();
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout).trim(), "299400");
    let log = s.agent_log();
    assert!(
        count(&log, "host-to-guest switched to segment") >= 3,
        "{log}"
    );
}

#[test]
fn concurrent_clients_follow_rotations() {
    let s = Session::start("rotate-many", &["--max-file-size", "65536"]);
    let children: Vec<_> = (0..4)
        .map(|i| {
            let script = format!("[Console]::Out.Write('{i}' * 100000)");
            s.spawn_exec(&["--shell", "powershell", &script], Stdio::null())
        })
        .collect();
    for (i, c) in children.into_iter().enumerate() {
        let o = wait_output(c, Duration::from_secs(120));
        assert_eq!(code(&o), 0, "client {i}: {}", text(&o.stderr));
        assert_eq!(o.stdout.len(), 100_000, "client {i}");
        let digit = b'0' + i as u8;
        assert!(o.stdout.iter().all(|&b| b == digit), "client {i}");
    }
    assert!(count(&s.agent_log(), "guest-to-host switched to segment") >= 4);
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
    // The agent and the disk guard are gone.
    wait_gone(s.agent_pid, "agent");
    wait_gone(s.guard_pid, "disk guard");
}

fn mklink_junction(link: &Path, target: &Path) {
    let ok = Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .unwrap()
        .status
        .success();
    assert!(ok, "mklink /J {} failed", link.display());
}

#[test]
fn stop_removes_sandbox_sub_folders_and_next_start_works() {
    let s = Session::start("rxtree", &[]);
    assert_eq!(code(&s.exec(&["exit 0"])), 0);
    // What a sandbox process could leave in rx: nested folders, and
    // junctions to host folders whose content must survive the cleanup.
    let outside = home_for("rxtree-outside");
    std::fs::write(outside.join("keep.txt"), b"host data").unwrap();
    let rx = s.root.join("rx");
    std::fs::create_dir_all(rx.join("sub").join("deeper")).unwrap();
    std::fs::write(rx.join("sub").join("file"), b"x").unwrap();
    std::fs::write(rx.join("sub").join("deeper").join("ro"), b"y").unwrap();
    let mut p = std::fs::metadata(rx.join("sub").join("deeper").join("ro"))
        .unwrap()
        .permissions();
    p.set_readonly(true);
    std::fs::set_permissions(rx.join("sub").join("deeper").join("ro"), p).unwrap();
    mklink_junction(&rx.join("link"), &outside);
    mklink_junction(&rx.join("sub").join("link"), &outside);

    let o = s.stop();
    assert!(o.status.success(), "stop failed: {}", text(&o.stderr));
    assert!(!s.root.exists(), "session dir still present");
    assert!(!s.home.join("session.state").exists());
    assert!(
        outside.join("keep.txt").is_file(),
        "a junction target was deleted"
    );
    wait_gone(s.agent_pid, "agent");
    wait_gone(s.guard_pid, "disk guard");

    // The next session starts normally in the same home.
    let o = cmd(&s.home)
        .args(["start", "--local", "--handshake-timeout", "20"])
        .args(["--min-free-space", "1048576"])
        .output()
        .unwrap();
    let out = text(&o.stdout);
    let pid = |p: &str, sep: char| -> u32 {
        out.lines()
            .find_map(|l| l.strip_prefix(p))
            .and_then(|v| v.split(sep).next())
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0)
    };
    // Owns the second session: stopped (and its processes killed) on drop.
    let next = Session {
        home: s.home.clone(),
        root: PathBuf::new(),
        agent_pid: pid("agent: pid ", ' '),
        guard_pid: pid("disk guard: pid ", ','),
    };
    assert!(
        o.status.success(),
        "second start failed: {out}\n{}",
        text(&o.stderr)
    );
    assert_eq!(code(&next.exec(&["exit 7"])), 7);
    drop(next);
    let _ = std::fs::remove_dir_all(&outside);
}

#[test]
fn start_refuses_low_free_space() {
    let home = home_for("lowfree");
    let o = cmd(&home)
        .args(["start", "--local", "--handshake-timeout", "20"])
        .args(["--min-free-space", &u64::MAX.to_string()])
        .output()
        .unwrap();
    assert_eq!(code(&o), 1);
    let err = text(&o.stderr);
    assert!(
        err.contains("free space") && err.contains("--min-free-space"),
        "{err}"
    );
    assert!(!home.join("session.state").exists());
    let sessions = home.join("sessions");
    let left = std::fs::read_dir(&sessions).map(|d| d.count()).unwrap_or(0);
    assert_eq!(left, 0, "a session folder was created");
}

#[test]
fn start_refuses_session_cap_below_transport_limits() {
    let home = home_for("smallcap");
    let o = cmd(&home)
        .args(["start", "--local", "--min-free-space", "0"])
        .args(["--max-session-bytes", "1000000"])
        .output()
        .unwrap();
    assert_eq!(code(&o), 1);
    assert!(
        text(&o.stderr).contains("--max-session-bytes must be at least"),
        "{}",
        text(&o.stderr)
    );
    assert!(!home.join("session.state").exists());
}

#[test]
fn guard_is_reported_by_status() {
    let s = Session::start("guardstatus", &[]);
    assert!(process_running(s.guard_pid), "guard not running");
    let o = cmd(&s.home).arg("status").output().unwrap();
    assert_eq!(code(&o), 0, "{}", text(&o.stdout));
    let out = text(&o.stdout);
    let line = out
        .lines()
        .find(|l| l.starts_with("disk guard:"))
        .unwrap_or_else(|| panic!("no guard line in {out}"));
    assert!(line.contains("(running)"), "{line}");
    assert!(
        line.contains("session") && line.contains("of 4.0 GiB"),
        "{line}"
    );
}

#[test]
fn guard_stops_session_over_byte_cap() {
    // Smallest accepted cap for a 64 KiB transport: 64 KiB + the margin.
    let cap = 65536 + wsb_core::host::guard::SESSION_BYTES_MARGIN as usize;
    let s = Session::start(
        "guardcap",
        &[
            "--max-file-size",
            "65536",
            "--max-session-bytes",
            &cap.to_string(),
            "--guard-interval-ms",
            "100",
        ],
    );
    assert_eq!(code(&s.exec(&["exit 0"])), 0);
    // What a sandbox process could do: write into rx, mostly in an
    // alternate data stream (not part of the plain file size).
    let junk = s.root.join("rx").join("junk.bin");
    std::fs::write(&junk, vec![0u8; 1024]).unwrap();
    std::fs::write(format!("{}:hidden", junk.display()), vec![0u8; cap + 1]).unwrap();
    let t = Instant::now();
    while s.home.join("session.state").exists() {
        assert!(
            t.elapsed() < Duration::from_secs(30),
            "guard did not stop the session"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    wait_gone(s.agent_pid, "agent");
    wait_gone(s.guard_pid, "disk guard");
    let why = std::fs::read_to_string(s.home.join("guard-stop.txt")).unwrap();
    assert!(why.contains("--max-session-bytes"), "{why}");
    assert!(!s.root.exists(), "session dir still present");
    // The CLI explains why the session is gone.
    let o = s.exec(&["exit 0"]);
    assert_eq!(code(&o), 125);
    assert!(
        text(&o.stderr).contains("disk guard"),
        "{}",
        text(&o.stderr)
    );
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

fn put(s: &Session, args: &[&str]) -> Output {
    let child = cmd(&s.home)
        .arg("put")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_output(child, Duration::from_secs(60))
}

fn put_field(o: &Output, key: &str) -> String {
    text(&o.stdout)
        .lines()
        .find_map(|l| l.strip_prefix(key))
        .unwrap_or_else(|| panic!("no {key:?} in {}", text(&o.stdout)))
        .trim()
        .to_string()
}

#[test]
fn put_stages_and_verifies_files() {
    let s = Session::start("put", &[]);
    let staging = s.root.join("staging");
    let transfers = || std::fs::read_dir(&staging).unwrap().count();
    let src = s.home.join("input.txt");
    std::fs::write(&src, b"hello from the host\r\n").unwrap();

    let o = put(&s, &[src.to_str().unwrap()]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let path = PathBuf::from(put_field(&o, "path:"));
    // The local agent reads the host path: one new transfer folder.
    assert!(path.starts_with(&staging), "{}", path.display());
    assert_eq!(path.file_name().unwrap(), "input.txt");
    assert_eq!(put_field(&o, "size:"), "21");
    let sha = put_field(&o, "sha256:");
    assert_eq!(
        sha,
        "15376beea05a799694f1feed97766b17916995fd85b8faacf25d137edb8b9395"
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"hello from the host\r\n");
    let shown = s.exec(&["type", path.to_str().unwrap()]);
    assert_eq!(text(&shown.stdout).trim_end(), "hello from the host");

    // Another name, another transfer folder: names are never reused.
    let o = put(&s, &[src.to_str().unwrap(), "renamed.txt"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let renamed = PathBuf::from(put_field(&o, "path:"));
    assert_eq!(renamed.file_name().unwrap(), "renamed.txt");
    assert_ne!(renamed.parent(), path.parent());
    assert_eq!(transfers(), 2);

    // Refusals leave nothing in the staging folder.
    for args in [
        vec![src.to_str().unwrap(), r"a\b"],
        vec![src.to_str().unwrap(), "NUL.txt"],
        vec!["--max-size", "20", src.to_str().unwrap()],
        vec![s.home.join("missing").to_str().unwrap()],
        vec![s.home.to_str().unwrap(), "dir"],
    ] {
        let o = put(&s, &args);
        assert_eq!(code(&o), 1, "{args:?} accepted: {}", text(&o.stdout));
        assert!(!text(&o.stderr).is_empty());
    }
    assert_eq!(transfers(), 2);

    // The guest check refuses a wrong size or hash.
    let agent = s.root.join("agent").join("wsb-agent.exe");
    let check = |size: &str, hash: &str| {
        code(&s.exec(&[
            "--direct",
            agent.to_str().unwrap(),
            "check-staged",
            "--path",
            path.to_str().unwrap(),
            "--size",
            size,
            "--sha256",
            hash,
        ]))
    };
    assert_eq!(check("21", &sha), 0);
    assert_ne!(check("20", &sha), 0);
    assert_ne!(check("21", &"0".repeat(64)), 0);

    let o = s.stop();
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert!(!s.root.exists(), "session dir still present");
}

fn get(s: &Session, args: &[&str]) -> Output {
    let child = cmd(&s.home)
        .arg("get")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_output(child, Duration::from_secs(60))
}

#[test]
fn get_brings_files_to_the_quarantine() {
    let s = Session::start("get", &[]);
    let session = s.root.file_name().unwrap().to_str().unwrap().to_string();
    let quarantine = s.home.join("quarantine").join(format!("{session}-get"));
    let out = s.root.join("rx").join("out");
    // The local agent reads host paths: this file stands for a guest file.
    let src = s.home.join("result.txt");
    std::fs::write(&src, b"hello from the host\r\n").unwrap();

    let o = get(&s, &[src.to_str().unwrap()]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let path = PathBuf::from(put_field(&o, "path:"));
    assert!(path.starts_with(&quarantine), "{}", path.display());
    assert_eq!(path.file_name().unwrap(), "result.txt");
    assert_eq!(put_field(&o, "size:"), "21");
    assert_eq!(
        put_field(&o, "sha256:"),
        "15376beea05a799694f1feed97766b17916995fd85b8faacf25d137edb8b9395"
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"hello from the host\r\n");
    let mut zone = path.clone().into_os_string();
    zone.push(":Zone.Identifier");
    assert!(std::fs::read_to_string(&zone).unwrap().contains("ZoneId=3"));
    assert_eq!(
        std::fs::read_dir(&out).unwrap().count(),
        0,
        "transfer folder left in rx\\out"
    );
    assert!(src.exists(), "the source is copied, not moved");

    // With a host folder: moved there, nothing new left in the quarantine.
    let dest = s.home.join("dest");
    std::fs::create_dir(&dest).unwrap();
    let o = get(&s, &[src.to_str().unwrap(), dest.to_str().unwrap()]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert_eq!(
        PathBuf::from(put_field(&o, "path:")),
        dest.join("result.txt")
    );
    assert_eq!(
        std::fs::read(dest.join("result.txt")).unwrap(),
        b"hello from the host\r\n"
    );
    assert_eq!(std::fs::read_dir(&quarantine).unwrap().count(), 1);
    // An existing file is never replaced: the copy stays in the quarantine.
    std::fs::write(dest.join("result.txt"), b"mine").unwrap();
    let o = get(&s, &[src.to_str().unwrap(), dest.to_str().unwrap()]);
    assert_eq!(code(&o), 1);
    assert!(text(&o.stderr).contains("stays in"), "{}", text(&o.stderr));
    assert_eq!(std::fs::read(dest.join("result.txt")).unwrap(), b"mine");
    assert_eq!(std::fs::read_dir(&quarantine).unwrap().count(), 2);

    // Refusals leave nothing in rx\out or the quarantine.
    let bad_name = s.home.join("a:b");
    for args in [
        vec!["--max-size", "20", src.to_str().unwrap()],
        vec![s.home.join("missing.txt").to_str().unwrap()],
        vec![s.root.join("rx").to_str().unwrap()],
        vec![bad_name.to_str().unwrap()],
        vec![r"C:\x\NUL"],
        vec![
            src.to_str().unwrap(),
            s.home.join("nofolder").to_str().unwrap(),
        ],
    ] {
        let o = get(&s, &args);
        assert_eq!(code(&o), 1, "{args:?} accepted: {}", text(&o.stdout));
        assert!(!text(&o.stderr).is_empty());
    }
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0);
    assert_eq!(std::fs::read_dir(&quarantine).unwrap().count(), 2);

    // The quarantine outlives the session: the user reviews it.
    let o = s.stop();
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert!(!s.root.exists(), "session dir still present");
    assert!(path.exists());
}
