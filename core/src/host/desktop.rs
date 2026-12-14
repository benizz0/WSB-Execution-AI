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
/// Once opened, the file is deleted through the same handle (never by path,
/// never recursively), whether the checks passed or not: a rejected file
/// does not stay in `rx\` either. A folder or link under the announced name
/// cannot be opened as a file and is left to the session cleanup. Nothing
/// else in `shots` is ever opened.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::desktop::{IMAGE_ID_LEN, image_file_name};
    use std::process::Command;

    const PNG_SIG: &[u8] = b"\x89PNG\r\n\x1a\n";

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("wsbb-shots-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn png(len: usize) -> Vec<u8> {
        let mut d = PNG_SIG.to_vec();
        d.extend((0..len - PNG_SIG.len()).map(|i| (i * 31) as u8));
        d
    }

    /// Announce `data` under the name made from `id`, as the agent does.
    fn announce(id: u8, data: &[u8]) -> ImageFile {
        ImageFile {
            info: ImageInfo {
                format: ImageFormat::Png,
                width: 10,
                height: 10,
                screen_width: 10,
                screen_height: 10,
                data_len: data.len() as u32,
            },
            name: image_file_name(&[id; IMAGE_ID_LEN], ImageFormat::Png),
            sha256: crate::sha256::digest(data),
        }
    }

    fn junction(link: &Path, target: &Path) {
        let ok = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "mklink /J failed");
    }

    #[test]
    fn valid_file_is_read_and_removed() {
        let d = tmp("valid");
        let data = png(5000);
        let f = announce(1, &data);
        fs::write(d.join(&f.name), &data).unwrap();
        fs::write(d.join("other.png"), b"untouched").unwrap();
        assert_eq!(take_image_file(&d, &f).unwrap(), data);
        assert!(!d.join(&f.name).exists(), "the file must be removed");
        assert!(d.join("other.png").exists(), "only the announced name");
        // Announced once, read once: a second take finds nothing.
        assert!(take_image_file(&d, &f).is_err());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn read_only_file_is_removed() {
        let d = tmp("readonly");
        let data = png(100);
        let f = announce(2, &data);
        let p = d.join(&f.name);
        fs::write(&p, &data).unwrap();
        let mut perm = fs::metadata(&p).unwrap().permissions();
        perm.set_readonly(true);
        fs::set_permissions(&p, perm).unwrap();
        assert_eq!(take_image_file(&d, &f).unwrap(), data);
        assert!(!p.exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn mismatches_are_rejected_and_the_file_removed() {
        let d = tmp("mismatch");
        let data = png(1000);
        type Change = Box<dyn Fn(&mut ImageFile, &mut Vec<u8>)>;
        let cases: Vec<(&str, Change)> = vec![
            ("size", Box::new(|f, _| f.info.data_len += 1)),
            ("hash", Box::new(|f, _| f.sha256[0] ^= 1)),
            (
                "signature",
                Box::new(|f, d| {
                    d[0] = b'X';
                    f.sha256 = crate::sha256::digest(d);
                }),
            ),
            ("content", Box::new(|_, d| d[500] ^= 0xff)),
        ];
        for (i, (what, change)) in cases.into_iter().enumerate() {
            let mut f = announce(0x10 + i as u8, &data);
            let mut written = data.clone();
            change(&mut f, &mut written);
            fs::write(d.join(&f.name), &written).unwrap();
            assert!(take_image_file(&d, &f).is_err(), "{what} accepted");
            assert!(!d.join(&f.name).exists(), "{what}: file left");
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn oversized_announce_is_refused_before_opening() {
        let d = tmp("oversized");
        let data = png(100);
        let mut f = announce(3, &data);
        fs::write(d.join(&f.name), &data).unwrap();
        f.info.data_len = MAX_IMAGE_BYTES + 1;
        assert!(take_image_file(&d, &f).is_err());
        assert!(d.join(&f.name).exists(), "not opened, not removed");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn bad_names_are_never_opened() {
        let d = tmp("names");
        let data = png(100);
        let target = d.join("victim.png");
        fs::write(&target, &data).unwrap();
        for name in [
            "victim.png",
            "..\\victim.png",
            "sub\\victim.png",
            "C:victim.png",
            &format!("{}.png:x", "ab".repeat(IMAGE_ID_LEN)),
        ] {
            let mut f = announce(4, &data);
            f.name = name.into();
            assert!(take_image_file(&d, &f).is_err(), "{name:?} accepted");
        }
        assert!(target.exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn shots_folder_must_be_a_plain_directory() {
        let d = tmp("dirjunction");
        let outside = tmp("dirjunction-target");
        let data = png(100);
        let f = announce(5, &data);
        fs::write(outside.join(&f.name), &data).unwrap();
        let shots = d.join("shots");
        junction(&shots, &outside);
        let e = take_image_file(&shots, &f).unwrap_err();
        assert!(e.contains("not a plain directory"), "{e}");
        assert!(outside.join(&f.name).exists(), "junction target touched");
        fs::remove_dir(&shots).unwrap(); // the junction only
        let _ = fs::remove_dir_all(&d);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn announced_name_that_is_a_link_or_folder_is_refused() {
        let d = tmp("filejunction");
        let outside = tmp("filejunction-target");
        let data = png(100);
        fs::write(outside.join("keep.bin"), b"keep").unwrap();
        // A junction under the announced name: a directory, so it cannot
        // even be opened as a file; the target is never entered.
        let f = announce(6, &data);
        junction(&d.join(&f.name), &outside);
        assert!(take_image_file(&d, &f).is_err());
        assert!(outside.join("keep.bin").exists());
        // A plain folder under the announced name.
        let g = announce(7, &data);
        fs::create_dir(d.join(&g.name)).unwrap();
        fs::write(d.join(&g.name).join("inner"), b"x").unwrap();
        assert!(take_image_file(&d, &g).is_err());
        assert!(d.join(&g.name).join("inner").exists(), "no recursion");
        let _ = fs::remove_dir_all(&d);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn hard_link_is_refused() {
        let d = tmp("hardlink");
        let data = png(100);
        let other = d.join("elsewhere.bin");
        fs::write(&other, &data).unwrap();
        let f = announce(8, &data);
        fs::hard_link(&other, d.join(&f.name)).unwrap();
        let e = take_image_file(&d, &f).unwrap_err();
        assert!(e.contains("hard links"), "{e}");
        assert!(other.exists(), "the other name stays");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn missing_file_fails_after_the_open_timeout() {
        let d = tmp("missing");
        let data = png(100);
        let f = announce(9, &data);
        let t = Instant::now();
        assert!(take_image_file(&d, &f).is_err());
        assert!(t.elapsed() >= IMAGE_OPEN_TIMEOUT);
        let _ = fs::remove_dir_all(&d);
    }
}
