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
use std::io::{self, Read};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_SHARING_VIOLATION, GENERIC_READ, HWND, INVALID_HANDLE_VALUE, LPARAM,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FileDispositionInfo, FileDispositionInfoEx, SetFileInformationByHandle,
};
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
    DesktopRequest, DesktopResult, ImageFile, ImageFormat, ImageInfo, MAX_IMAGE_BYTES, SHOTS_DIR,
    check_image_file_name,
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
/// Wait for an announced screenshot file to open. The agent renames it
/// before sending the result and guest writes show on the host within
/// milliseconds (spike #4): this only absorbs a slow disk.
const IMAGE_OPEN_TIMEOUT: Duration = Duration::from_secs(2);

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

/// Send one request and wait for its result. A screenshot result names a
/// file in `rx\shots\`, read and removed by [`take_image_file`].
pub fn request(ch: &mut HostChannel, req: &DesktopRequest) -> Result<Reply, String> {
    let sid = ch.alloc_stream()?;
    ch.send(&Frame::new(MessageType::DesktopRequest, sid, req.encode()))?;
    let deadline = Instant::now() + REQUEST_TIMEOUT;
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
            MessageType::DesktopResult => match DesktopResult::decode(&f.payload) {
                Ok(DesktopResult::Text(t)) => break Ok(Reply::Text(t)),
                Ok(DesktopResult::Image(file)) => {
                    let shots = ch.state.layout().rx_dir().join(SHOTS_DIR);
                    break take_image_file(&shots, &file)
                        .map(|data| Reply::Image(file.info, data))
                        .map_err(|e| format!("screenshot file {}: {e}", file.name));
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

// ---------------------------------------------------------------------------
// Screenshot files
// ---------------------------------------------------------------------------

/// Read and remove the screenshot file announced in `file`, in the folder
/// `shots` (`rx\shots\` of the session, written by the sandbox).
///
/// The sandbox controls everything in that folder, so nothing is trusted:
/// - the name must be one the agent can produce (hex id and extension);
/// - `shots` itself must be a plain directory, not a link or junction, and
///   is kept from being renamed or replaced while the file is handled;
/// - the file is opened without following a reparse point, must be a plain
///   file with a single link and exactly the announced size (at most
///   [`MAX_IMAGE_BYTES`]), and nobody else can write or delete it while it
///   is open;
/// - its content must have the announced SHA-256 and the signature of the
///   announced format.
///
/// The file is then deleted through the same handle (never by path, never
/// recursively), whether the checks passed or not: a rejected file does not
/// stay in `rx\` either. Nothing else in `shots` is ever opened.
pub fn take_image_file(shots: &Path, file: &ImageFile) -> Result<Vec<u8>, String> {
    let info = &file.info;
    check_image_file_name(&file.name, info.format)?;
    if info.data_len == 0 || info.data_len > MAX_IMAGE_BYTES {
        return Err(format!("bad announced size {}", info.data_len));
    }
    let _pin = pin_plain_dir(shots).map_err(|e| format!("{}: {e}", shots.display()))?;
    let path = shots.join(&file.name);
    let f = open_announced(&path).map_err(|e| format!("cannot open: {e}"))?;
    let checked = check_and_read(&f, file);
    let removed = delete_open_file(&f);
    drop(f);
    let data = checked?;
    if let Err(e) = removed {
        // The image is valid; the file only counts against the disk guard
        // until the session is stopped and its folder removed.
        eprintln!("wsb-bridge: cannot remove {}: {e}", path.display());
    }
    Ok(data)
}

fn check_and_read(f: &fs::File, file: &ImageFile) -> Result<Vec<u8>, String> {
    let info = &file.info;
    let meta = win::file_info(f).map_err(|e| e.to_string())?;
    if meta.is_reparse_point() || meta.attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        return Err("not a plain file".into());
    }
    if meta.links != 1 {
        return Err(format!("{} hard links", meta.links));
    }
    if meta.size != info.data_len as u64 {
        return Err(format!(
            "size {} differs from the announced {}",
            meta.size, info.data_len
        ));
    }
    let mut data = Vec::with_capacity(info.data_len as usize);
    f.take(info.data_len as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|e| format!("read: {e}"))?;
    if data.len() != info.data_len as usize {
        return Err(format!(
            "read {} bytes, announced {}",
            data.len(),
            info.data_len
        ));
    }
    if !info.format.matches(&data) {
        return Err(format!("not a {:?} image", info.format));
    }
    if crate::sha256::digest(&data) != file.sha256 {
        return Err("SHA-256 differs from the announced one".into());
    }
    Ok(data)
}

/// Open `path` as a plain directory without following a final reparse
/// point, and keep it from being renamed, replaced or deleted while the
/// handle is open (no `FILE_SHARE_DELETE`).
fn pin_plain_dir(path: &Path) -> io::Result<fs::File> {
    let f = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let meta = win::file_info(&f)?;
    if meta.is_reparse_point() || meta.attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(io::Error::other("not a plain directory"));
    }
    Ok(f)
}

/// Open an announced file for reading and deletion, without following a
/// reparse point; others may only read it while it is open. Retried while
/// it is not visible yet or still held by the writer.
fn open_announced(path: &Path) -> io::Result<fs::File> {
    let until = Instant::now() + IMAGE_OPEN_TIMEOUT;
    loop {
        let r = fs::OpenOptions::new()
            .access_mode(GENERIC_READ | DELETE)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path);
        match r {
            Err(e)
                if (e.kind() == io::ErrorKind::NotFound
                    || e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32))
                    && Instant::now() < until =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            r => return r,
        }
    }
}

/// Delete the file behind an open handle (opened with `DELETE` access): the
/// file that was checked, whatever its path points to by now. A read-only
/// attribute, which the sandbox can set, does not prevent it.
fn delete_open_file(f: &fs::File) -> io::Result<()> {
    let h = f.as_raw_handle();
    let ex = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE
            | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
            | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    };
    let ok = unsafe {
        SetFileInformationByHandle(
            h,
            FileDispositionInfoEx,
            &ex as *const _ as *const _,
            size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    if ok != 0 {
        return Ok(());
    }
    // File systems without the extended class: plain delete-on-close.
    let plain = FILE_DISPOSITION_INFO { DeleteFile: true };
    let ok = unsafe {
        SetFileInformationByHandle(
            h,
            FileDispositionInfo,
            &plain as *const _ as *const _,
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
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
