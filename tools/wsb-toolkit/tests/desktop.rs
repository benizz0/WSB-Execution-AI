//! Desktop agent tested on the host with read-only requests only (info,
//! screenshot, window list, malformed requests). No mouse or keyboard input
//! is sent: on the host it would drive the real desktop. Input is verified
//! in a real sandbox (see docs/benchmark.md).

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use wsb_core::host::client::{
    ChannelKind, DesktopState, HostChannel, SessionMode, SessionState, wait_handshake,
};
use wsb_core::host::desktop::{Reply, request};
use wsb_core::host::sandbox::{SandboxOptions, SessionLayout};
use wsb_core::protocol::desktop::{DesktopRequest, ImageFormat, MouseButton};
use wsb_core::protocol::{
    DEFAULT_MAX_PAYLOAD, ErrorPayload, Frame, Hello, MAX_SUPPORTED_VERSION, MIN_SUPPORTED_VERSION,
    MessageType, SESSION_STREAM, write_frame,
};
use wsb_core::transport::{FileWriter, G2H_FORMAT, H2G_FORMAT, PollConfig, create_transport_file};
use wsb_core::win::FileIdentity;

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
const MAX_FILE: u64 = 64 * 1024 * 1024;

struct Agent {
    child: Child,
    state: SessionState,
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.state.root);
    }
}

fn start_agent(name: &str, width: u32) -> Agent {
    let home = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("dt-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    let layout = SessionLayout::create(&home, "d").unwrap();
    let tx_id = create_transport_file(&layout.desktop_tx_file(), H2G_FORMAT, MAX_FILE).unwrap();
    let rx_id = create_transport_file(&layout.desktop_rx_file(), G2H_FORMAT, MAX_FILE).unwrap();
    std::fs::write(layout.desktop_lock_file(), [0u8; 16]).unwrap();
    let mut w = FileWriter::open(
        &layout.desktop_tx_file(),
        H2G_FORMAT,
        MAX_FILE,
        false,
        true,
        Some(tx_id),
    )
    .unwrap();
    let hello = Hello {
        min_version: MIN_SUPPORTED_VERSION,
        max_version: MAX_SUPPORTED_VERSION,
        selected_version: 0,
        pid: std::process::id(),
        max_payload: DEFAULT_MAX_PAYLOAD,
        info: "test host".into(),
    };
    write_frame(
        &mut w,
        &Frame::new(MessageType::Hello, SESSION_STREAM, hello.encode()),
        DEFAULT_MAX_PAYLOAD,
    )
    .unwrap();
    let child = Command::new(agent_bin())
        .arg("desktop-agent")
        .arg("--tx")
        .arg(layout.desktop_tx_file())
        .arg("--rx")
        .arg(layout.desktop_rx_file())
        .arg("--log")
        .arg(layout.desktop_log())
        .args(["--width", &width.to_string()])
        .args(["--max-file-size", &MAX_FILE.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let dummy = FileIdentity {
        volume_serial: 0,
        file_index: 0,
    };
    let state = SessionState {
        mode: SessionMode::Local,
        sandbox_id: String::new(),
        root: layout.root.clone(),
        tx_id: dummy,
        rx_id: dummy,
        max_file_size: MAX_FILE,
        max_payload: DEFAULT_MAX_PAYLOAD,
        agent_pid: 0,
        agent_info: String::new(),
        created: 0,
        sandbox: SandboxOptions::default(),
        desktop: Some(DesktopState {
            tx_id,
            rx_id,
            max_file_size: MAX_FILE,
            width,
            agent_pid: 0,
            agent_info: String::new(),
        }),
        guard: None,
    };
    let h = wait_handshake(&state, ChannelKind::Desktop, Duration::from_secs(20))
        .expect("desktop agent handshake");
    assert!(h.info.contains("role=desktop"), "{}", h.info);
    Agent { child, state }
}

fn channel(a: &Agent) -> HostChannel {
    HostChannel::open_kind(a.state.clone(), ChannelKind::Desktop, PollConfig::default()).unwrap()
}

fn text(r: Reply) -> String {
    match r {
        Reply::Text(t) => t,
        Reply::Image(..) => panic!("unexpected image"),
    }
}

/// Logical width of this machine's primary screen for a given maximum.
fn logical_width(info: &str) -> (u32, u32) {
    let l = info
        .lines()
        .find_map(|l| l.strip_prefix("logical: "))
        .expect("logical line");
    let dims = l.split_whitespace().next().unwrap();
    let (w, h) = dims.split_once('x').unwrap();
    (w.parse().unwrap(), h.parse().unwrap())
}

#[test]
fn info_screenshot_and_windows() {
    let a = start_agent("shot", 640);
    let mut ch = channel(&a);
    let info = text(request(&mut ch, &DesktopRequest::Info).unwrap());
    assert!(info.contains("screen: "), "{info}");
    let (lw, lh) = logical_width(&info);
    assert!(lw <= 640 && lw > 0 && lh > 0, "{info}");

    for (format, quality) in [(ImageFormat::Png, 80), (ImageFormat::Jpeg, 60)] {
        let t = Instant::now();
        match request(&mut ch, &DesktopRequest::Screenshot { format, quality }) {
            Ok(Reply::Image(i, data)) => {
                assert_eq!((i.width, i.height), (lw, lh));
                assert_eq!(i.format, format);
                assert_eq!(i.data_len as usize, data.len());
                assert!(format.matches(&data));
                eprintln!(
                    "{format:?} {}x{} {} bytes in {:?}",
                    i.width,
                    i.height,
                    data.len(),
                    t.elapsed()
                );
            }
            Ok(Reply::Text(t)) => panic!("unexpected text {t}"),
            // A locked or headless test machine has no input desktop.
            Err(e) if e.contains("input desktop") => eprintln!("screenshot skipped: {e}"),
            Err(e) => panic!("screenshot failed: {e}"),
        }
    }

    match request(&mut ch, &DesktopRequest::Windows) {
        Ok(r) => assert!(!text(r).is_empty()),
        Err(e) => assert!(e.contains("input desktop"), "{e}"),
    }
}

#[test]
fn invalid_requests_get_errors_and_agent_survives() {
    let a = start_agent("bad", 800);
    let mut ch = channel(&a);
    // Out of the logical screen: refused before any input is injected.
    let err = request(
        &mut ch,
        &DesktopRequest::Click {
            x: 100_000,
            y: 5,
            button: MouseButton::Left,
            count: 1,
        },
    )
    .err()
    .expect("click outside the screen must fail");
    assert!(
        err.contains("outside the screen") || err.contains("input desktop"),
        "{err}"
    );

    // Malformed payload (unknown operation) on a fresh stream.
    let sid = ch.alloc_stream().unwrap();
    ch.send(&Frame::new(
        MessageType::DesktopRequest,
        sid,
        vec![200, 0, 0, 0],
    ))
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let f = ch.frames.read_frame(Some(deadline), None).unwrap();
        if f.stream_id == sid {
            assert_eq!(f.msg_type, MessageType::Error);
            let p = ErrorPayload::decode(&f.payload).unwrap();
            assert!(
                p.message.contains("unknown desktop operation"),
                "{}",
                p.message
            );
            break;
        }
    }

    // Still answering.
    let info = text(request(&mut ch, &DesktopRequest::Info).unwrap());
    assert!(info.contains("logical: "));

    // Shutdown is acknowledged and the process exits.
    ch.send(&Frame::empty(MessageType::Shutdown, SESSION_STREAM))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let f = ch.frames.read_frame(Some(deadline), None).unwrap();
        if f.stream_id == SESSION_STREAM && f.msg_type == MessageType::Shutdown {
            break;
        }
    }
    let mut a = a;
    let until = Instant::now() + Duration::from_secs(10);
    while a.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < until, "desktop agent did not exit");
        std::thread::sleep(Duration::from_millis(50));
    }
}
