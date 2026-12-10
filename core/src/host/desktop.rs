//! Host side of the desktop agent: remote desktop client handling
//! (`wsb connect`, window hidden), agent start in the user session, and the
//! `desktop` commands.
//!
//! The desktop agent needs an interactive session: the sandbox only has one
//! while a remote desktop client is connected. `start --desktop` therefore
//! runs `wsb connect`, starts the agent with `wsb exec --run-as
//! ExistingLogin`, then hides the client window. Closing that window
//! disconnects the session and the agent loses its desktop (`desktop
//! reconnect` restores it).

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HWND, INVALID_HANDLE_VALUE, LPARAM};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_STYLE, GetWindowLongW, GetWindowThreadProcessId, IsWindowVisible, SW_HIDE,
    SW_RESTORE, SW_SHOWMINNOACTIVE, ShowWindow, WS_CAPTION,
};

use super::client::{
    ChannelKind, HostChannel, SessionMode, SessionState, load_session, sanitize_line,
    wait_handshake,
};
use super::sandbox::{self, GUEST_AGENT_EXE, GUEST_RX_DIR, GUEST_TX_DIR};
use crate::protocol::desktop::{
    DesktopRequest, DesktopResult, ImageFormat, ImageInfo, MAX_IMAGE_BYTES,
};
use crate::protocol::{ErrorCode, ErrorPayload, Frame, MessageType, ReadError, SESSION_STREAM};
use crate::transport::PollConfig;
use crate::win;

/// Process of the Windows Sandbox remote desktop client.
const CLIENT_EXE: &str = "WindowsSandboxRemoteSession.exe";
/// Answer deadline of one desktop request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Wait for the client window after `wsb connect`.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
/// `wsb exec --run-as ExistingLogin` fails until the user session exists.
const LOGON_TIMEOUT: Duration = Duration::from_secs(120);
const DESKTOP_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// Remote desktop client (host process)
// ---------------------------------------------------------------------------

fn client_pids() -> Vec<u32> {
    let mut pids = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return pids;
        }
        let mut pe: PROCESSENTRY32W = std::mem::zeroed();
        pe.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snap, &mut pe) != 0;
        while more {
            let end = pe.szExeFile.iter().position(|&c| c == 0).unwrap_or(260);
            let name = String::from_utf16_lossy(&pe.szExeFile[..end]);
            if name.eq_ignore_ascii_case(CLIENT_EXE) {
                pids.push(pe.th32ProcessID);
            }
            more = Process32NextW(snap, &mut pe) != 0;
        }
        CloseHandle(snap);
    }
    pids
}

unsafe extern "system" fn collect_window(hwnd: HWND, lparam: LPARAM) -> windows_sys::core::BOOL {
    let list = unsafe { &mut *(lparam as *mut Vec<HWND>) };
    list.push(hwnd);
    1
}

/// Top-level framed windows (title bar) of the client processes `pids`.
fn client_windows(pids: &[u32]) -> Vec<HWND> {
    if pids.is_empty() {
        return Vec::new();
    }
    let mut all: Vec<HWND> = Vec::new();
    unsafe {
        EnumWindows(Some(collect_window), &mut all as *mut Vec<HWND> as LPARAM);
    }
    all.into_iter()
        .filter(|&h| unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, &mut pid);
            pids.contains(&pid) && (GetWindowLongW(h, GWL_STYLE) as u32 & WS_CAPTION) == WS_CAPTION
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClientState {
    None,
    Visible,
    Hidden,
}

fn client_state() -> ClientState {
    let wins = client_windows(&client_pids());
    if wins.is_empty() {
        ClientState::None
    } else if wins.iter().any(|&h| unsafe { IsWindowVisible(h) } != 0) {
        ClientState::Visible
    } else {
        ClientState::Hidden
    }
}

fn show_client(cmd: i32) -> usize {
    let wins = client_windows(&client_pids());
    for &h in &wins {
        unsafe {
            ShowWindow(h, cmd);
        }
    }
    wins.len()
}

/// Run `wsb connect` and wait for the client window (minimized). Returns
/// once the window exists; the user session may still be logging on.
fn connect_client(sandbox_id: &str) -> Result<(), String> {
    let before = client_pids();
    sandbox::wsb_connect(sandbox_id)?;
    let until = Instant::now() + CONNECT_TIMEOUT;
    loop {
        let new: Vec<u32> = client_pids()
            .into_iter()
            .filter(|p| !before.contains(p))
            .collect();
        let wins = client_windows(&new);
        if !wins.is_empty() {
            for h in wins {
                unsafe {
                    ShowWindow(h, SW_SHOWMINNOACTIVE);
                }
            }
            return Ok(());
        }
        if Instant::now() >= until {
            return Err(format!(
                "no {CLIENT_EXE} window within {}s after `wsb connect`",
                CONNECT_TIMEOUT.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

// ---------------------------------------------------------------------------
// Start
// ---------------------------------------------------------------------------

/// Connect the client, start the desktop agent in the user session, wait for
/// its Hello and hide the client window. Returns a one-line summary.
pub fn bring_up(home: &Path, state: &mut SessionState) -> Result<String, String> {
    let t = Instant::now();
    let d = state.desktop.clone().ok_or("desktop not configured")?;
    connect_client(&state.sandbox_id)?;
    eprintln!(
        "wsb-bridge: remote desktop client connected in {:.1}s",
        t.elapsed().as_secs_f64()
    );
    let cmd = format!(
        "\"{GUEST_AGENT_EXE}\" desktop-agent --detach --tx \"{GUEST_TX_DIR}\\{f}\" --rx \"{GUEST_RX_DIR}\\{f}\" --log \"{GUEST_RX_DIR}\\{log}\" --width {} --max-file-size {} --max-payload {}",
        d.width,
        d.max_file_size,
        state.max_payload,
        f = sandbox::DESKTOP_FILE,
        log = sandbox::DESKTOP_LOG,
    );
    sandbox::wsb_exec(&state.sandbox_id, "ExistingLogin", &cmd, LOGON_TIMEOUT)
        .map_err(|e| format!("cannot start the desktop agent in the user session: {e}"))?;
    let hello = wait_handshake(state, ChannelKind::Desktop, DESKTOP_HANDSHAKE_TIMEOUT)
        .map_err(|e| format!("desktop agent: {e}"))?;
    if let Some(ds) = state.desktop.as_mut() {
        ds.agent_pid = hello.pid;
        ds.agent_info = hello.info.clone();
    }
    state.save(home).map_err(|e| e.to_string())?;
    // The agent may answer before the session has its input desktop.
    let mut ch =
        HostChannel::open_kind(state.clone(), ChannelKind::Desktop, PollConfig::default())?;
    let info = wait_input_desktop(&mut ch)?;
    let hidden = show_client(SW_HIDE);
    eprintln!(
        "wsb-bridge: desktop agent ready in {:.1}s, {hidden} client window(s) hidden",
        t.elapsed().as_secs_f64()
    );
    Ok(format!("agent pid {}, {}", hello.pid, summary_line(&info)))
}

/// Poll `Info` until the agent reports the normal input desktop. Returns
/// the last Info text.
fn wait_input_desktop(ch: &mut HostChannel) -> Result<String, String> {
    let until = Instant::now() + CONNECT_TIMEOUT;
    loop {
        let info = match request(ch, &DesktopRequest::Info)? {
            Reply::Text(t) => t,
            Reply::Image(..) => return Err("unexpected image reply".into()),
        };
        if info.contains("input desktop: Default") {
            return Ok(info);
        }
        if Instant::now() >= until {
            return Err(format!(
                "the desktop agent still has no input desktop:
{}",
                sanitize_line(&info)
            ));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// "screen 2736x1111, logical 1280x520" from an Info reply.
fn summary_line(info: &str) -> String {
    let field = |k: &str| {
        info.lines()
            .find_map(|l| l.strip_prefix(k))
            .map(|v| v.split_whitespace().next().unwrap_or("").to_string())
            .unwrap_or_else(|| "?".into())
    };
    sanitize_line(&format!(
        "screen {}, logical {}",
        field("screen: "),
        field("logical: ")
    ))
}

// ---------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------

pub enum Reply {
    Text(String),
    Image(ImageInfo, Vec<u8>),
}

/// Send one request and wait for its result. Image bytes arrive in
/// `DesktopData` frames before the final `DesktopResult`; everything is
/// bounded and checked (size, declared length, image signature).
pub fn request(ch: &mut HostChannel, req: &DesktopRequest) -> Result<Reply, String> {
    let sid = ch.alloc_stream()?;
    ch.send(&Frame::new(MessageType::DesktopRequest, sid, req.encode()))?;
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let mut data: Vec<u8> = Vec::new();
    let result = loop {
        let f = match ch
            .frames
            .read_frame(Some(deadline), Some(win::ctrl_c_flag()))
        {
            Ok(f) => f,
            Err(e) if e.is_timeout() => {
                break Err(format!(
                    "no answer from the desktop agent within {}s",
                    REQUEST_TIMEOUT.as_secs()
                ));
            }
            Err(ReadError::Frame(e)) => {
                break Err(format!(
                    "corrupt desktop guest-to-host stream ({e}); stop the session"
                ));
            }
            Err(e) => break Err(e.to_string()),
        };
        if f.stream_id == SESSION_STREAM {
            match f.msg_type {
                MessageType::Shutdown => break Err("desktop agent shut down".into()),
                MessageType::Error => {
                    if let Ok(p) = ErrorPayload::decode(&f.payload)
                        && p.code == ErrorCode::TransportLimit
                    {
                        break Err(format!(
                            "{}; stop and restart the session",
                            sanitize_line(&p.message)
                        ));
                    }
                }
                _ => {}
            }
            continue;
        }
        if f.stream_id != sid {
            continue; // another client's request
        }
        match f.msg_type {
            MessageType::DesktopData => {
                if data.len() + f.payload.len() > MAX_IMAGE_BYTES as usize {
                    break Err(format!("image larger than {MAX_IMAGE_BYTES} bytes"));
                }
                data.extend_from_slice(&f.payload);
            }
            MessageType::DesktopResult => match DesktopResult::decode(&f.payload) {
                Ok(DesktopResult::Text(t)) if data.is_empty() => break Ok(Reply::Text(t)),
                Ok(DesktopResult::Text(_)) => {
                    break Err("unexpected data before a text result".into());
                }
                Ok(DesktopResult::Image(info)) => {
                    if info.data_len as usize != data.len() {
                        break Err(format!(
                            "image size mismatch: announced {}, received {}",
                            info.data_len,
                            data.len()
                        ));
                    }
                    if !info.format.matches(&data) {
                        break Err(format!("received data is not a {:?} image", info.format));
                    }
                    break Ok(Reply::Image(info, std::mem::take(&mut data)));
                }
                Err(e) => break Err(format!("bad desktop result: {e}")),
            },
            MessageType::Error => {
                let msg = ErrorPayload::decode(&f.payload)
                    .map(|p| p.message)
                    .unwrap_or_else(|e| e.to_string());
                break Err(sanitize_line(&msg));
            }
            MessageType::Heartbeat => {}
            other => break Err(format!("unexpected {other:?} frame from the desktop agent")),
        }
    };
    ch.save_checkpoint();
    result
}

fn open_channel() -> Result<HostChannel, String> {
    let st = load_session()?;
    if st.desktop.is_none() {
        return Err("this session has no desktop agent (start it with `start --desktop`)".into());
    }
    HostChannel::open_kind(st, ChannelKind::Desktop, PollConfig::default())
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

pub struct ScreenshotOptions {
    pub output: Option<PathBuf>,
    pub format: ImageFormat,
    pub quality: u8,
}

/// `desktop screenshot`: save the image (data from the sandbox, written only
/// to the path given by the user; nothing interprets it on the host).
pub fn screenshot(o: ScreenshotOptions) -> Result<(), String> {
    let mut ch = open_channel()?;
    win::install_ctrl_c_handler();
    let t = Instant::now();
    let req = DesktopRequest::Screenshot {
        format: o.format,
        quality: o.quality,
    };
    let (info, data) = match request(&mut ch, &req)? {
        Reply::Image(i, d) => (i, d),
        Reply::Text(_) => return Err("unexpected text reply".into()),
    };
    let path = o
        .output
        .unwrap_or_else(|| PathBuf::from(format!("screenshot.{}", info.format.extension())));
    fs::write(&path, &data).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    println!(
        "{}: {}x{} {:?}, {} bytes (screen {}x{}, {:.0} ms)",
        path.display(),
        info.width,
        info.height,
        info.format,
        data.len(),
        info.screen_width,
        info.screen_height,
        t.elapsed().as_secs_f64() * 1e3
    );
    Ok(())
}

/// Any request with a text result (input, windows, info...).
pub fn simple(req: DesktopRequest) -> Result<(), String> {
    let mut ch = open_channel()?;
    win::install_ctrl_c_handler();
    match request(&mut ch, &req)? {
        Reply::Text(t) => {
            let t = sanitize_line(&t);
            print!("{t}");
            if !t.ends_with('\n') {
                println!();
            }
            Ok(())
        }
        Reply::Image(..) => Err("unexpected image reply".into()),
    }
}

/// `desktop type --stdin`: text read from this process's stdin.
pub fn read_stdin_text() -> Result<String, String> {
    let mut buf = Vec::new();
    std::io::stdin()
        .lock()
        .take(crate::protocol::desktop::MAX_TYPE_TEXT as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("cannot read stdin: {e}"))?;
    String::from_utf8(buf).map_err(|_| "stdin is not valid UTF-8".into())
}

fn require_wsb(st: &SessionState) -> Result<(), String> {
    if st.mode != SessionMode::Wsb || st.desktop.is_none() {
        return Err("this session has no desktop agent (start it with `start --desktop`)".into());
    }
    Ok(())
}

/// `desktop reconnect`: reopen the remote desktop client if it is gone (the
/// session was disconnected), wait until the agent has its desktop back,
/// then hide the client window again.
pub fn reconnect() -> Result<(), String> {
    let st = load_session()?;
    require_wsb(&st)?;
    let t = Instant::now();
    if client_state() == ClientState::None {
        connect_client(&st.sandbox_id)?;
        println!("client reconnected in {:.1}s", t.elapsed().as_secs_f64());
    }
    let mut ch = HostChannel::open_kind(st, ChannelKind::Desktop, PollConfig::default())?;
    let info = wait_input_desktop(&mut ch)?;
    let hidden = show_client(SW_HIDE);
    println!(
        "desktop available ({}), {hidden} client window(s) hidden, {:.1}s",
        summary_line(&info),
        t.elapsed().as_secs_f64()
    );
    Ok(())
}

/// `desktop show` / `desktop hide`: client window visibility. A visible
/// client lets a person watch (and interfere with) the session; closing it
/// disconnects the session.
pub fn set_client_visible(visible: bool) -> Result<(), String> {
    let st = load_session()?;
    require_wsb(&st)?;
    let n = show_client(if visible { SW_RESTORE } else { SW_HIDE });
    if n == 0 {
        return Err("no remote desktop client window (run `wsb-toolkit desktop reconnect`)".into());
    }
    if visible {
        println!("client window shown; closing it disconnects the desktop (use `desktop hide`)");
    } else {
        println!("client window hidden");
    }
    Ok(())
}

/// Desktop lines of `status`. Returns false if the agent does not answer.
pub fn print_status(st: &SessionState) -> bool {
    let Some(d) = &st.desktop else {
        return true;
    };
    println!(
        "desktop agent: pid {} {}",
        d.agent_pid,
        sanitize_line(&d.agent_info)
    );
    println!(
        "desktop client: {}",
        match client_state() {
            ClientState::None => "NOT CONNECTED (run `wsb-toolkit desktop reconnect`)",
            ClientState::Visible => "connected, window visible",
            ClientState::Hidden => "connected, window hidden",
        }
    );
    let r = HostChannel::open_kind(st.clone(), ChannelKind::Desktop, PollConfig::default())
        .and_then(|mut ch| request(&mut ch, &DesktopRequest::Info));
    match r {
        Ok(Reply::Text(info)) => {
            let desktop = info
                .lines()
                .find_map(|l| l.strip_prefix("input desktop: "))
                .unwrap_or("?");
            println!(
                "desktop: {}, input desktop {}",
                summary_line(&info),
                sanitize_line(desktop)
            );
            true
        }
        Ok(Reply::Image(..)) => false,
        Err(e) => {
            println!("desktop: FAILED ({e})");
            false
        }
    }
}
