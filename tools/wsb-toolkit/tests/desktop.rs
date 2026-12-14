//! Desktop agent tested on the host with read-only requests only (info,
//! screenshot, window list, malformed requests). No mouse or keyboard input
//! is sent: on the host it would drive the real desktop. Input is verified
//! in a real sandbox (see docs/benchmark.md).

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use wsb_core::host::client::{
    ChannelKind, DesktopState, HostChannel, SessionMode, SessionState, transport_usage,
    wait_handshake,
};
use wsb_core::host::desktop::{Reply, request};
use wsb_core::host::sandbox::{SandboxOptions, SessionLayout};
use wsb_core::protocol::desktop::{DesktopRequest, ImageFormat, MouseButton, SHOTS_DIR};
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
    start_agent_with(name, width, MAX_FILE)
}

/// Agent whose transport files hold `max_file` bytes.
fn start_agent_with(name: &str, width: u32, max_file: u64) -> Agent {
    let home = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("dt-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    let layout = SessionLayout::create(&home, "d").unwrap();
    let tx_id = create_transport_file(&layout.desktop_tx_file(), H2G_FORMAT, max_file).unwrap();
    let rx_id = create_transport_file(&layout.desktop_rx_file(), G2H_FORMAT, max_file).unwrap();
    std::fs::write(layout.desktop_lock_file(), [0u8; 16]).unwrap();
    let mut w = FileWriter::open(
        &layout.desktop_tx_file(),
        H2G_FORMAT,
        max_file,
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
        .args(["--max-file-size", &max_file.to_string()])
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
        max_file_size: max_file,
        max_payload: DEFAULT_MAX_PAYLOAD,
        agent_pid: 0,
        agent_info: String::new(),
        created: 0,
        sandbox: SandboxOptions::default(),
        desktop: Some(DesktopState {
            tx_id,
            rx_id,
            max_file_size: max_file,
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

/// Files left in the session's `rx\shots\` folder.
fn shots_left(a: &Agent) -> Vec<String> {
    match std::fs::read_dir(a.state.layout().rx_dir().join(SHOTS_DIR)) {
        Ok(d) => d
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    }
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

    assert!(shots_left(&a).is_empty(), "{:?}", shots_left(&a));

    match request(&mut ch, &DesktopRequest::Windows) {
        Ok(r) => assert!(!text(r).is_empty()),
        Err(e) => assert!(e.contains("input desktop"), "{e}"),
    }
}

/// Screenshots no longer go through the transport file: with a 1 MiB
/// desktop transport, which held about 3 PNG screenshots of this size
/// before (#5), take many more, and nothing piles up in `rx\shots\`.
#[test]
fn more_screenshots_than_the_transport_file_holds() {
    const SMALL: u64 = 1024 * 1024;
    let a = start_agent_with("many", 640, SMALL);
    let mut ch = channel(&a);
    let req = DesktopRequest::Screenshot {
        format: ImageFormat::Png,
        quality: 80,
    };
    let mut total = 0u64;
    let mut n = 0;
    while total < 4 * SMALL && n < 200 {
        match request(&mut ch, &req) {
            Ok(Reply::Image(i, data)) => {
                assert_eq!(i.data_len as usize, data.len());
                assert!(ImageFormat::Png.matches(&data));
                total += data.len() as u64;
                n += 1;
            }
            Ok(Reply::Text(t)) => panic!("unexpected text {t}"),
            Err(e) if e.contains("input desktop") => {
                eprintln!("screenshots skipped: {e}");
                return;
            }
            Err(e) => panic!("screenshot {n} failed: {e}"),
        }
    }
    eprintln!("{n} PNG screenshots, {total} bytes through a {SMALL}-byte transport");
    assert!(
        total >= 4 * SMALL,
        "screenshots too small to pass the limit"
    );
    let used = std::fs::metadata(a.state.layout().desktop_rx_file())
        .unwrap()
        .len();
    assert!(used <= SMALL + 64 * 1024, "transport file grew to {used}");
    assert!(shots_left(&a).is_empty(), "{:?}", shots_left(&a));
    // Still answering.
    let info = text(request(&mut ch, &DesktopRequest::Info).unwrap());
    assert!(info.contains("logical: "));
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

#[test]
fn requests_go_on_through_transport_rotations() {
    // 64 KiB files: a few hundred short results fill several segments.
    const SMALL: u64 = 64 * 1024;
    let a = start_agent_with("rotate", 800, SMALL);
    let mut ch = channel(&a);
    let mut total = 0u64;
    let mut n = 0;
    while total < 5 * SMALL {
        let info = text(request(&mut ch, &DesktopRequest::Info).unwrap());
        assert!(info.contains("logical: "), "{info}");
        total += info.len() as u64;
        n += 1;
    }
    let usage = transport_usage(&a.state, ChannelKind::Desktop);
    let segment = usage.segment.unwrap();
    eprintln!("{n} requests, {total} bytes of results, segment {segment}");
    assert!(segment >= 4, "segment {segment}");
    // A new client of the same channel works in the current segment.
    drop(ch);
    let mut ch = channel(&a);
    let info = text(request(&mut ch, &DesktopRequest::Info).unwrap());
    assert!(info.contains("logical: "));
    let log = std::fs::read_to_string(a.state.layout().desktop_log()).unwrap_or_default();
    for k in 1..=segment {
        let line = format!("switched to transport segment {k}\n");
        assert_eq!(log.matches(&line).count(), 1, "{line}{log}");
    }
    // Left segments are deleted.
    let layout = a.state.layout();
    let mut files = Vec::new();
    for d in [layout.tx_dir(), layout.rx_dir()] {
        for e in std::fs::read_dir(d).unwrap() {
            let name = e.unwrap().file_name().to_string_lossy().into_owned();
            if name.starts_with("desktop.") && name.ends_with(".bin") {
                files.push(name);
            }
        }
    }
    assert!(files.len() <= 4, "{files:?}");
    assert!(!files.iter().any(|f| f == "desktop.bin"), "{files:?}");
}
