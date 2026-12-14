//! Desktop agent: runs in the interactive user session of the sandbox
//! (started with `wsb exec --run-as ExistingLogin` once a client is
//! connected) and serves screen captures and mouse/keyboard input on its own
//! pair of transport files.
//!
//! Requests are processed one at a time, in order. Coordinates are logical
//! (see [`crate::protocol::desktop`]). Screenshots are written to their own
//! files in `rx\shots\`, next to the guest-to-host transport file.

use std::collections::hash_map::RandomState;
use std::ffi::c_void;
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Write};
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::thread::sleep;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{GetLastError, HGLOBAL, HWND, LPARAM, POINT, RECT};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HALFTONE, ReleaseDC, SRCCOPY, SelectObject,
    SetBrushOrgEx, SetStretchBltMode, StretchBlt,
};
use windows_sys::Win32::Graphics::GdiPlus::{
    EncoderParameter, EncoderParameterValueTypeLong, EncoderParameters, EncoderQuality,
    GdipCreateBitmapFromScan0, GdipDisposeImage, GdipSaveImageToStream, GdiplusShutdown,
    GdiplusStartup, GdiplusStartupInput, GdiplusStartupOutput, GpBitmap, GpImage,
};
use windows_sys::Win32::System::Com::StructuredStorage::{
    CreateStreamOnHGlobal, GetHGlobalFromStream,
};
use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_READOBJECTS, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_KEYBOARD, INPUT_MOUSE, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
    MAPVK_VK_TO_VSC, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_WHEEL, MapVirtualKeyW, SendInput, VK_MENU, VK_RETURN, VK_TAB,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, EnumWindows, GWL_EXSTYLE, GetCursorPos, GetForegroundWindow,
    GetSystemMetrics, GetWindowLongW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId,
    IsIconic, IsWindowVisible, SM_CXSCREEN, SM_CYSCREEN, SW_RESTORE, SetCursorPos,
    SetForegroundWindow, SetProcessDPIAware, ShowWindow, WHEEL_DELTA, WS_EX_TOOLWINDOW,
};
use windows_sys::core::GUID;

use super::agent::{
    SegmentFiles, accept_rotation, agent_info, handshake, instance_mutex_name, open_segment,
};
use super::log;
use crate::protocol::desktop::{
    DesktopRequest, DesktopResult, IMAGE_ID_LEN, ImageFile, ImageFormat, ImageInfo, MouseButton,
    SHOTS_DIR, image_file_name, is_extended_key, logical_size, to_physical,
};
use crate::protocol::{
    ErrorCode, ErrorPayload, Frame, FrameReader, HEADER_LEN, MessageType, ReadError, Rotate,
    SESSION_STREAM, write_frame,
};
use crate::transport::{FileReader, FileWriter, G2H_FORMAT, H2G_FORMAT, PollConfig};
use crate::win;
use wsb_core::sha256;

/// Bytes kept free at the end of the guest-to-host file to report a
/// transport-limit error.
const LIMIT_RESERVE: u64 = 8 * 1024;
pub use crate::protocol::desktop::DEFAULT_DESKTOP_WIDTH;

#[derive(Debug, Clone)]
pub struct DesktopConfig {
    pub tx_path: PathBuf,
    pub rx_path: PathBuf,
    pub log_path: Option<PathBuf>,
    pub poll: PollConfig,
    pub max_file_size: u64,
    pub max_payload: u32,
    /// Width of the logical screen space (screenshots and coordinates).
    pub width: u32,
    pub handshake_timeout: Duration,
    pub unbuffered_reads: bool,
}

impl DesktopConfig {
    pub fn new(tx_path: PathBuf, rx_path: PathBuf) -> Self {
        Self {
            tx_path,
            rx_path,
            log_path: None,
            poll: PollConfig::default(),
            max_file_size: crate::transport::DEFAULT_MAX_FILE_SIZE,
            max_payload: crate::protocol::DEFAULT_MAX_PAYLOAD,
            width: DEFAULT_DESKTOP_WIDTH,
            handshake_timeout: Duration::from_secs(60),
            unbuffered_reads: true,
        }
    }
}

pub fn run(cfg: DesktopConfig) -> Result<(), String> {
    if let Some(p) = &cfg.log_path {
        super::init_log(p);
    }
    // Physical pixels everywhere (no DPI virtualization of coordinates).
    unsafe {
        SetProcessDPIAware();
    }
    // Local namespace: the desktop agent only runs in the user session.
    let _instance = win::single_instance(&instance_mutex_name("Local", "desktop", &cfg.tx_path))
        .map_err(|e| format!("cannot create instance mutex: {e}"))?
        .ok_or("another desktop agent is already serving this transport")?;

    let reader = FileReader::open(
        &cfg.tx_path,
        H2G_FORMAT,
        cfg.poll,
        cfg.max_file_size,
        cfg.unbuffered_reads,
        None,
    )
    .map_err(|e| format!("open {}: {e}", cfg.tx_path.display()))?;
    let mut writer = FileWriter::open(
        &cfg.rx_path,
        G2H_FORMAT,
        cfg.max_file_size,
        false,
        false,
        None,
    )
    .map_err(|e| format!("open {}: {e}", cfg.rx_path.display()))?;
    let mut frames = FrameReader::new(reader, cfg.max_payload);
    // `rx\shots\`: same read-write mapping as the guest-to-host file.
    let shots_dir = cfg
        .rx_path
        .parent()
        .ok_or("the guest-to-host file has no parent folder")?
        .join(SHOTS_DIR);
    let info = format!("{};role=desktop;session={}", agent_info(), session_id());
    let max_payload_out = handshake(
        &mut frames,
        &mut writer,
        cfg.max_payload,
        cfg.handshake_timeout,
        info,
    )?;
    let mut agent = DesktopAgent {
        width: cfg.width,
        soft_limit: cfg.max_file_size.saturating_sub(LIMIT_RESERVE),
        request_at: cfg.max_file_size / 2,
        requested: false,
        segment: 0,
        writer,
        max_payload_out,
        gdiplus: None,
        shots_dir,
        shot_count: 0,
        cfg,
    };
    agent.main_loop(&mut frames)
}

struct DesktopAgent {
    width: u32,
    soft_limit: u64,
    /// Length of the guest-to-host file from which the next segment is
    /// requested, and whether it was.
    request_at: u64,
    requested: bool,
    /// Current transport segment.
    segment: u64,
    writer: FileWriter,
    max_payload_out: u32,
    gdiplus: Option<Gdiplus>,
    /// Folder of the screenshot files (`rx\shots\`).
    shots_dir: PathBuf,
    /// Screenshots written so far (part of the unique file id).
    shot_count: u64,
    cfg: DesktopConfig,
}

enum Reply {
    Text(String),
    Image(ImageInfo, Vec<u8>),
}

impl DesktopAgent {
    fn main_loop(&mut self, frames: &mut FrameReader) -> Result<(), String> {
        loop {
            let f = match frames.read_frame(Some(Instant::now() + Duration::from_millis(250)), None)
            {
                Ok(f) => f,
                Err(e) if e.is_timeout() => continue,
                Err(ReadError::Frame(e)) => {
                    return Err(format!("corrupt host-to-guest stream: {e}"));
                }
                Err(e) => return Err(format!("reading requests: {e}")),
            };
            match f.msg_type {
                MessageType::Heartbeat => {
                    self.send(Frame::new(MessageType::Heartbeat, f.stream_id, f.payload))?
                }
                MessageType::Rotate if f.stream_id == SESSION_STREAM => {
                    if let Err(e) = self.rotate(frames, &f.payload) {
                        let msg = format!("transport rotation failed, desktop agent stopping: {e}");
                        log(&msg);
                        let p = ErrorPayload::new(ErrorCode::RotationFailed, msg.clone());
                        let _ = write_frame(
                            &mut self.writer,
                            &Frame::new(MessageType::Error, SESSION_STREAM, p.encode()),
                            self.max_payload_out,
                        );
                        return Err(msg);
                    }
                }
                MessageType::Shutdown if f.stream_id == SESSION_STREAM => {
                    log("shutdown requested");
                    self.send(Frame::empty(MessageType::Shutdown, SESSION_STREAM))?;
                    return Ok(());
                }
                MessageType::DesktopRequest if f.stream_id != SESSION_STREAM => {
                    self.handle(f.stream_id, &f.payload)?
                }
                other => self.error(
                    f.stream_id,
                    ErrorCode::Protocol,
                    format!("unexpected {other:?} frame"),
                )?,
            }
        }
    }

    /// Switch to the segment announced by the host's `Rotate` frame: close
    /// the current guest-to-host file with the same frame and continue in
    /// the files of the new segment.
    fn rotate(&mut self, frames: &mut FrameReader, payload: &[u8]) -> Result<(), String> {
        let seg = accept_rotation(frames, self.segment, payload)?;
        let files = SegmentFiles {
            tx: &self.cfg.tx_path,
            rx: &self.cfg.rx_path,
            poll: self.cfg.poll,
            capacity: self.cfg.max_file_size,
            unbuffered: self.cfg.unbuffered_reads,
            flush_each_write: false,
        };
        let (reader, writer) = open_segment(&files, seg)?;
        // Inside the reserve: always fits.
        let marker = Frame::new(
            MessageType::Rotate,
            SESSION_STREAM,
            Rotate { segment: seg }.encode(),
        );
        write_frame(&mut self.writer, &marker, self.max_payload_out)
            .map_err(|e| format!("writer stopped: {e}"))?;
        self.writer = writer;
        *frames = FrameReader::new(reader, self.cfg.max_payload);
        self.segment = seg;
        self.requested = false;
        log(&format!("switched to transport segment {seg}"));
        Ok(())
    }

    /// Append a frame, keeping room for a final transport-limit error. Asks
    /// the host for the next segment once the file is half full.
    fn send(&mut self, frame: Frame) -> Result<(), String> {
        let len = (HEADER_LEN + frame.payload.len()) as u64;
        if self.writer.len() + len > self.soft_limit {
            let msg = format!(
                "guest-to-host transport limit reached ({} bytes), desktop agent stopping",
                self.writer.len()
            );
            log(&msg);
            let err = ErrorPayload::new(ErrorCode::TransportLimit, msg.clone());
            let _ = write_frame(
                &mut self.writer,
                &Frame::new(MessageType::Error, SESSION_STREAM, err.encode()),
                self.max_payload_out,
            );
            return Err(msg);
        }
        write_frame(&mut self.writer, &frame, self.max_payload_out)
            .map_err(|e| format!("writer stopped: {e}"))?;
        // After the data that crossed the threshold: the host checks how
        // far into the file a request comes.
        if !self.requested && self.writer.len() > self.request_at {
            self.requested = true;
            let next = Rotate {
                segment: self.segment + 1,
            };
            log(&format!("asking for transport segment {}", next.segment));
            write_frame(
                &mut self.writer,
                &Frame::new(MessageType::RotateRequest, SESSION_STREAM, next.encode()),
                self.max_payload_out,
            )
            .map_err(|e| format!("writer stopped: {e}"))?;
        }
        Ok(())
    }

    fn error(&mut self, sid: u32, code: ErrorCode, msg: String) -> Result<(), String> {
        let p = ErrorPayload::new(code, msg);
        self.send(Frame::new(MessageType::Error, sid, p.encode()))
    }

    fn handle(&mut self, sid: u32, payload: &[u8]) -> Result<(), String> {
        let req = match DesktopRequest::decode(payload) {
            Ok(r) => r,
            Err(e) => return self.error(sid, ErrorCode::Protocol, e.to_string()),
        };
        let t = Instant::now();
        let res = self.execute(&req);
        let ms = t.elapsed().as_millis();
        match res {
            Ok(Reply::Text(text)) => {
                log(&format!("{} ok ({ms} ms)", req.op_name()));
                let r = DesktopResult::Text(text).encode();
                self.send(Frame::new(MessageType::DesktopResult, sid, r))
            }
            Ok(Reply::Image(info, data)) => {
                self.shot_count += 1;
                let name = image_file_name(&self.unique_id(), info.format);
                let path = self.shots_dir.join(&name);
                if let Err(e) = publish_file(&self.shots_dir, &name, &data) {
                    let msg = format!("cannot write the screenshot file {name}: {e}");
                    log(&msg);
                    return self.error(sid, ErrorCode::DesktopFailed, msg);
                }
                log(&format!(
                    "screenshot {}x{} {} bytes, {name} ({ms} ms)",
                    info.width,
                    info.height,
                    data.len()
                ));
                let r = DesktopResult::Image(ImageFile {
                    info,
                    name,
                    sha256: sha256::digest(&data),
                })
                .encode();
                let sent = self.send(Frame::new(MessageType::DesktopResult, sid, r));
                if sent.is_err() {
                    // Nobody will read it.
                    let _ = fs::remove_file(&path);
                }
                sent
            }
            Err(e) => {
                log(&format!("{} failed: {e}", req.op_name()));
                self.error(sid, ErrorCode::DesktopFailed, e)
            }
        }
    }

    /// Id of a new screenshot file: unique within the session (the folder
    /// is per session), never reused. Mixes randomly keyed hashes of the
    /// standard library (seeded by the OS), the process id, the time and a
    /// counter.
    fn unique_id(&self) -> [u8; IMAGE_ID_LEN] {
        let mut h = sha256::Sha256::new();
        for _ in 0..2 {
            let mut r = RandomState::new().build_hasher();
            r.write_u64(self.shot_count);
            h.update(&r.finish().to_le_bytes());
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        h.update(&now.as_nanos().to_le_bytes());
        h.update(&std::process::id().to_le_bytes());
        h.update(&self.shot_count.to_le_bytes());
        let d = h.finish();
        let mut id = [0u8; IMAGE_ID_LEN];
        id.copy_from_slice(&d[..IMAGE_ID_LEN]);
        id
    }

    fn execute(&mut self, req: &DesktopRequest) -> Result<Reply, String> {
        let scr = Screen::current(self.width)?;
        if !matches!(req, DesktopRequest::Info) {
            input_desktop()?;
        }
        match req {
            DesktopRequest::Info => Ok(Reply::Text(info_text(&scr))),
            DesktopRequest::Screenshot { format, quality } => {
                if self.gdiplus.is_none() {
                    self.gdiplus = Some(Gdiplus::start()?);
                }
                let mut pixels = capture(&scr)?;
                let data = encode_image(&mut pixels, scr.lw, scr.lh, *format, *quality)?;
                let info = ImageInfo {
                    format: *format,
                    width: scr.lw,
                    height: scr.lh,
                    screen_width: scr.w,
                    screen_height: scr.h,
                    data_len: u32::try_from(data.len()).map_err(|_| "image too large")?,
                };
                Ok(Reply::Image(info, data))
            }
            DesktopRequest::Move { x, y } => {
                let p = scr.point(*x, *y)?;
                move_to(p)?;
                Ok(Reply::Text(format!("moved to {x},{y}")))
            }
            DesktopRequest::Click {
                x,
                y,
                button,
                count,
            } => {
                let p = scr.point(*x, *y)?;
                move_to(p)?;
                sleep(Duration::from_millis(30));
                let (down, up) = button_flags(*button);
                let mut inputs = Vec::new();
                for _ in 0..*count {
                    inputs.push(mouse_input(down, 0));
                    inputs.push(mouse_input(up, 0));
                }
                send_inputs(&inputs)?;
                Ok(Reply::Text(format!(
                    "clicked {button:?} x{count} at {x},{y}"
                )))
            }
            DesktopRequest::Drag { from, to, button } => {
                let a = scr.point(from.0, from.1)?;
                let b = scr.point(to.0, to.1)?;
                let (down, up) = button_flags(*button);
                move_to(a)?;
                sleep(Duration::from_millis(50));
                send_inputs(&[mouse_input(down, 0)])?;
                const STEPS: i32 = 20;
                let mut moved = Ok(());
                for i in 1..=STEPS {
                    sleep(Duration::from_millis(15));
                    let p = (a.0 + (b.0 - a.0) * i / STEPS, a.1 + (b.1 - a.1) * i / STEPS);
                    moved = move_to(p);
                    if moved.is_err() {
                        break;
                    }
                }
                sleep(Duration::from_millis(50));
                // Always release the button, even if a move failed.
                send_inputs(&[mouse_input(up, 0)])?;
                moved?;
                Ok(Reply::Text(format!(
                    "dragged {button:?} from {},{} to {},{}",
                    from.0, from.1, to.0, to.1
                )))
            }
            DesktopRequest::Scroll {
                x,
                y,
                amount,
                horizontal,
            } => {
                let p = scr.point(*x, *y)?;
                move_to(p)?;
                sleep(Duration::from_millis(30));
                // Wheel: positive delta = away from the user (up); the
                // protocol uses positive = down. Horizontal: positive = right.
                let (flag, step) = if *horizontal {
                    (MOUSEEVENTF_HWHEEL, WHEEL_DELTA as i32)
                } else {
                    (MOUSEEVENTF_WHEEL, -(WHEEL_DELTA as i32))
                };
                let delta = step * amount.signum();
                for _ in 0..amount.unsigned_abs() {
                    send_inputs(&[mouse_input(flag, delta)])?;
                    sleep(Duration::from_millis(10));
                }
                Ok(Reply::Text(format!("scrolled {amount} at {x},{y}")))
            }
            DesktopRequest::Type(text) => {
                let n = type_text(text)?;
                Ok(Reply::Text(format!("typed {n} characters")))
            }
            DesktopRequest::Key(keys) => {
                press_keys(keys)?;
                Ok(Reply::Text(format!("pressed {} key(s)", keys.len())))
            }
            DesktopRequest::Windows => Ok(Reply::Text(windows_text(&scr))),
            DesktopRequest::Activate(query) => activate(query).map(Reply::Text),
        }
    }
}

/// Write `data` to `dir\name` so that the host can never see it incomplete:
/// written under a temporary name in the same folder, closed, then renamed
/// (spike #4: a guest rename in `rx\` is seen on the host as one step). The
/// name is announced only after this returns.
fn publish_file(dir: &Path, name: &str, data: &[u8]) -> io::Result<()> {
    match fs::create_dir(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let stem = name.split('.').next().unwrap_or(name);
    let tmp = dir.join(format!("{stem}.tmp"));
    let written = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .and_then(|mut f| f.write_all(data));
    let renamed = written.and_then(|()| fs::rename(&tmp, dir.join(name)));
    if renamed.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    renamed
}

fn session_id() -> u32 {
    let mut s = u32::MAX;
    unsafe {
        ProcessIdToSessionId(std::process::id(), &mut s);
    }
    s
}

// ---------------------------------------------------------------------------
// Screen geometry
// ---------------------------------------------------------------------------

/// Physical size of the primary screen and the logical space derived from it.
struct Screen {
    w: u32,
    h: u32,
    lw: u32,
    lh: u32,
}

impl Screen {
    fn current(max_width: u32) -> Result<Self, String> {
        let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        if w <= 0 || h <= 0 {
            return Err(format!("no screen (size {w}x{h})"));
        }
        let (w, h) = (w as u32, h as u32);
        let (lw, lh) = logical_size(w, h, max_width);
        Ok(Self { w, h, lw, lh })
    }

    /// Logical point -> physical point; refuses points outside the screen.
    fn point(&self, x: i32, y: i32) -> Result<(i32, i32), String> {
        if x < 0 || y < 0 || x >= self.lw as i32 || y >= self.lh as i32 {
            return Err(format!(
                "point {x},{y} outside the screen (0..{} x 0..{})",
                self.lw, self.lh
            ));
        }
        Ok((
            to_physical(x, self.lw, self.w),
            to_physical(y, self.lh, self.h),
        ))
    }

    fn to_logical(&self, x: i32, y: i32) -> (i64, i64) {
        (
            x as i64 * self.lw as i64 / self.w as i64,
            y as i64 * self.lh as i64 / self.h as i64,
        )
    }
}

/// The input desktop must be the normal user desktop: it disappears when the
/// client window is closed (session disconnected).
fn input_desktop() -> Result<(), String> {
    let d = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
    if d.is_null() {
        let err = unsafe { GetLastError() };
        return Err(format!(
            "no input desktop (error {err}): the sandbox session is disconnected \
             (client window closed?); run `wsb-toolkit desktop reconnect` on the host"
        ));
    }
    let mut name = [0u16; 64];
    let mut needed = 0u32;
    let ok = unsafe {
        GetUserObjectInformationW(
            d,
            UOI_NAME,
            name.as_mut_ptr().cast(),
            (name.len() * 2) as u32,
            &mut needed,
        )
    };
    unsafe {
        CloseDesktop(d);
    }
    let name = if ok != 0 {
        utf16_until_nul(&name)
    } else {
        String::new()
    };
    if !name.eq_ignore_ascii_case("Default") {
        return Err(format!(
            "input desktop is {name:?}, not Default (locked or secure desktop)"
        ));
    }
    Ok(())
}

fn utf16_until_nul(b: &[u16]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf16_lossy(&b[..end])
}

fn info_text(scr: &Screen) -> String {
    let mut pt = POINT { x: 0, y: 0 };
    let cursor = if unsafe { GetCursorPos(&mut pt) } != 0 {
        let (x, y) = scr.to_logical(pt.x, pt.y);
        format!("{x},{y}")
    } else {
        "unknown".into()
    };
    let desktop = match input_desktop() {
        Ok(()) => "Default".to_string(),
        Err(e) => e,
    };
    let fg = unsafe { GetForegroundWindow() };
    format!(
        "screen: {}x{}\nlogical: {}x{} (screenshots and coordinates)\ncursor: {cursor}\ninput desktop: {desktop}\nforeground: {:?}\nsession: {} (pid {})\n",
        scr.w,
        scr.h,
        scr.lw,
        scr.lh,
        window_title(fg),
        session_id(),
        std::process::id()
    )
}

// ---------------------------------------------------------------------------
// Capture and encoding
// ---------------------------------------------------------------------------

/// Capture the primary screen scaled to the logical size, as top-down
/// 32-bit BGRX pixels.
fn capture(scr: &Screen) -> Result<Vec<u8>, String> {
    let (w, h, lw, lh) = (scr.w as i32, scr.h as i32, scr.lw as i32, scr.lh as i32);
    unsafe {
        let screen_dc = GetDC(null_mut());
        if screen_dc.is_null() {
            return Err("GetDC failed".into());
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: lw,
            biHeight: -lh, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };
        let mut bits: *mut c_void = null_mut();
        let dib = if mem_dc.is_null() {
            null_mut()
        } else {
            CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0)
        };
        let result = if dib.is_null() || bits.is_null() {
            Err(format!(
                "cannot create capture bitmap (error {})",
                GetLastError()
            ))
        } else {
            let old = SelectObject(mem_dc, dib);
            let ok = if lw == w && lh == h {
                BitBlt(mem_dc, 0, 0, lw, lh, screen_dc, 0, 0, SRCCOPY | CAPTUREBLT)
            } else {
                SetStretchBltMode(mem_dc, HALFTONE);
                SetBrushOrgEx(mem_dc, 0, 0, null_mut());
                StretchBlt(
                    mem_dc,
                    0,
                    0,
                    lw,
                    lh,
                    screen_dc,
                    0,
                    0,
                    w,
                    h,
                    SRCCOPY | CAPTUREBLT,
                )
            };
            let r = if ok == 0 {
                Err(format!("screen copy failed (error {})", GetLastError()))
            } else {
                let len = lw as usize * lh as usize * 4;
                Ok(std::slice::from_raw_parts(bits as *const u8, len).to_vec())
            };
            SelectObject(mem_dc, old);
            r
        };
        if !dib.is_null() {
            DeleteObject(dib);
        }
        if !mem_dc.is_null() {
            DeleteDC(mem_dc);
        }
        ReleaseDC(null_mut(), screen_dc);
        result
    }
}

/// GDI+ session (started on the first screenshot).
struct Gdiplus(usize);

impl Gdiplus {
    fn start() -> Result<Self, String> {
        let input = GdiplusStartupInput {
            GdiplusVersion: 1,
            DebugEventCallback: 0,
            SuppressBackgroundThread: 0,
            SuppressExternalCodecs: 0,
        };
        let mut token = 0usize;
        let mut output = GdiplusStartupOutput {
            NotificationHook: 0,
            NotificationUnhook: 0,
        };
        let st = unsafe { GdiplusStartup(&mut token, &input, &mut output) };
        if st != 0 {
            return Err(format!("GdiplusStartup failed (status {st})"));
        }
        Ok(Self(token))
    }
}

impl Drop for Gdiplus {
    fn drop(&mut self) {
        unsafe { GdiplusShutdown(self.0) }
    }
}

const PIXEL_FORMAT_32BPP_RGB: i32 = 0x0002_2009;
const CLSID_JPEG_ENCODER: GUID = GUID::from_u128(0x557cf401_1a04_11d3_9a73_0000f81ef32e);
const CLSID_PNG_ENCODER: GUID = GUID::from_u128(0x557cf406_1a04_11d3_9a73_0000f81ef32e);
const STREAM_SEEK_END: u32 = 2;

/// Start of the `IStream` vtable (IUnknown + ISequentialStream + Seek).
#[repr(C)]
struct IStreamVtbl {
    query_interface: usize,
    add_ref: usize,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    read: usize,
    write: usize,
    seek: unsafe extern "system" fn(*mut c_void, i64, u32, *mut u64) -> i32,
}

/// Owned COM stream backed by an HGLOBAL.
struct Stream(*mut c_void);

impl Stream {
    fn vtbl(&self) -> &IStreamVtbl {
        unsafe { &**(self.0 as *const *const IStreamVtbl) }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe {
            (self.vtbl().release)(self.0);
        }
    }
}

fn encode_image(
    pixels: &mut [u8],
    w: u32,
    h: u32,
    format: ImageFormat,
    quality: u8,
) -> Result<Vec<u8>, String> {
    unsafe {
        let mut bmp: *mut GpBitmap = null_mut();
        let st = GdipCreateBitmapFromScan0(
            w as i32,
            h as i32,
            (w * 4) as i32,
            PIXEL_FORMAT_32BPP_RGB,
            pixels.as_mut_ptr(),
            &mut bmp,
        );
        if st != 0 || bmp.is_null() {
            return Err(format!("GdipCreateBitmapFromScan0 failed (status {st})"));
        }
        let result = (|| {
            let mut raw: *mut c_void = null_mut();
            let hr = CreateStreamOnHGlobal(null_mut(), 1, &mut raw);
            if hr < 0 || raw.is_null() {
                return Err(format!("CreateStreamOnHGlobal failed (0x{hr:08x})"));
            }
            let stream = Stream(raw);
            let mut q = quality as u32;
            let params = EncoderParameters {
                Count: 1,
                Parameter: [EncoderParameter {
                    Guid: EncoderQuality,
                    NumberOfValues: 1,
                    Type: EncoderParameterValueTypeLong as u32,
                    Value: (&mut q as *mut u32).cast(),
                }],
            };
            let (clsid, p) = match format {
                ImageFormat::Png => (&CLSID_PNG_ENCODER, null()),
                ImageFormat::Jpeg => (&CLSID_JPEG_ENCODER, &params as *const EncoderParameters),
            };
            let st = GdipSaveImageToStream(bmp as *mut GpImage, stream.0, clsid, p);
            if st != 0 {
                return Err(format!("image encoding failed (GDI+ status {st})"));
            }
            let mut size = 0u64;
            let hr = (stream.vtbl().seek)(stream.0, 0, STREAM_SEEK_END, &mut size);
            if hr < 0 {
                return Err(format!("IStream::Seek failed (0x{hr:08x})"));
            }
            let mut hg: HGLOBAL = null_mut();
            let hr = GetHGlobalFromStream(stream.0, &mut hg);
            if hr < 0 || hg.is_null() {
                return Err(format!("GetHGlobalFromStream failed (0x{hr:08x})"));
            }
            if size == 0 || size as usize > GlobalSize(hg) {
                return Err("encoded image size inconsistent".into());
            }
            let p = GlobalLock(hg);
            if p.is_null() {
                return Err("GlobalLock failed".into());
            }
            let data = std::slice::from_raw_parts(p as *const u8, size as usize).to_vec();
            GlobalUnlock(hg);
            Ok(data)
        })();
        GdipDisposeImage(bmp as *mut GpImage);
        result
    }
}

// ---------------------------------------------------------------------------
// Input
// ---------------------------------------------------------------------------

fn mouse_input(flags: u32, data: i32) -> INPUT {
    let mut i: INPUT = unsafe { std::mem::zeroed() };
    i.r#type = INPUT_MOUSE;
    i.Anonymous.mi.dwFlags = flags;
    i.Anonymous.mi.mouseData = data as u32;
    i
}

fn key_input(vk: u16, scan: u16, flags: u32) -> INPUT {
    let mut i: INPUT = unsafe { std::mem::zeroed() };
    i.r#type = INPUT_KEYBOARD;
    i.Anonymous.ki.wVk = vk;
    i.Anonymous.ki.wScan = scan;
    i.Anonymous.ki.dwFlags = flags;
    i
}

fn send_inputs(inputs: &[INPUT]) -> Result<(), String> {
    if inputs.is_empty() {
        return Ok(());
    }
    let n = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            size_of::<INPUT>() as i32,
        )
    };
    if n as usize != inputs.len() {
        let err = unsafe { GetLastError() };
        return Err(format!(
            "SendInput injected {n}/{} events (error {err})",
            inputs.len()
        ));
    }
    Ok(())
}

fn move_to(p: (i32, i32)) -> Result<(), String> {
    if unsafe { SetCursorPos(p.0, p.1) } == 0 {
        let err = unsafe { GetLastError() };
        return Err(format!("SetCursorPos failed (error {err})"));
    }
    Ok(())
}

fn button_flags(b: MouseButton) -> (u32, u32) {
    match b {
        MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
    }
}

fn vk_inputs(vk: u16, up: bool) -> INPUT {
    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
    let mut flags = if up { KEYEVENTF_KEYUP } else { 0 };
    if is_extended_key(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    key_input(vk, scan, flags)
}

fn press_keys(keys: &[u16]) -> Result<(), String> {
    let mut inputs: Vec<INPUT> = keys.iter().map(|&k| vk_inputs(k, false)).collect();
    inputs.extend(keys.iter().rev().map(|&k| vk_inputs(k, true)));
    send_inputs(&inputs)
}

/// Type Unicode text. `\n` is sent as Enter and `\t` as Tab (real keys, which
/// applications handle better than the characters); `\r` is dropped.
fn type_text(text: &str) -> Result<usize, String> {
    let mut inputs = Vec::new();
    let mut count = 0;
    for c in text.chars() {
        match c {
            '\r' => continue,
            '\n' | '\t' => {
                let vk = if c == '\n' { VK_RETURN } else { VK_TAB };
                inputs.push(vk_inputs(vk, false));
                inputs.push(vk_inputs(vk, true));
            }
            c => {
                let mut buf = [0u16; 2];
                for &u in c.encode_utf16(&mut buf).iter() {
                    inputs.push(key_input(0, u, KEYEVENTF_UNICODE));
                    inputs.push(key_input(0, u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
                }
            }
        }
        count += 1;
    }
    // Small batches: very long injections can be dropped by busy applications.
    for chunk in inputs.chunks(64) {
        send_inputs(chunk)?;
        sleep(Duration::from_millis(10));
    }
    Ok(count)
}

// ---------------------------------------------------------------------------
// Windows
// ---------------------------------------------------------------------------

struct TopWindow {
    hwnd: HWND,
    pid: u32,
    title: String,
    rect: RECT,
    minimized: bool,
}

unsafe extern "system" fn collect_window(hwnd: HWND, lparam: LPARAM) -> windows_sys::core::BOOL {
    let list = unsafe { &mut *(lparam as *mut Vec<HWND>) };
    list.push(hwnd);
    1
}

fn window_title(hwnd: HWND) -> String {
    if hwnd.is_null() {
        return String::new();
    }
    let mut buf = [0u16; 512];
    let n = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// Visible, titled, non-tool, non-cloaked top-level windows, in Z order.
fn top_windows() -> Vec<TopWindow> {
    let mut handles: Vec<HWND> = Vec::new();
    unsafe {
        EnumWindows(
            Some(collect_window),
            &mut handles as *mut Vec<HWND> as LPARAM,
        );
    }
    let mut out = Vec::new();
    for hwnd in handles {
        unsafe {
            if IsWindowVisible(hwnd) == 0 {
                continue;
            }
            if GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW != 0 {
                continue;
            }
            let mut cloaked = 0u32;
            if DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED as u32,
                (&mut cloaked as *mut u32).cast(),
                4,
            ) >= 0
                && cloaked != 0
            {
                continue;
            }
            let title = window_title(hwnd);
            if title.trim().is_empty() {
                continue;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            let mut rect: RECT = std::mem::zeroed();
            GetWindowRect(hwnd, &mut rect);
            out.push(TopWindow {
                hwnd,
                pid,
                title,
                rect,
                minimized: IsIconic(hwnd) != 0,
            });
        }
    }
    out
}

fn windows_text(scr: &Screen) -> String {
    let fg = unsafe { GetForegroundWindow() };
    let mut s = String::new();
    for w in top_windows() {
        let (x, y) = scr.to_logical(w.rect.left, w.rect.top);
        let (r, b) = scr.to_logical(w.rect.right, w.rect.bottom);
        let mut flags = String::new();
        if w.hwnd == fg {
            flags.push_str(" foreground");
        }
        if w.minimized {
            flags.push_str(" minimized");
        }
        s.push_str(&format!(
            "0x{:x} pid={} {x},{y} {}x{}{flags} {:?}\n",
            w.hwnd as usize,
            w.pid,
            r - x,
            b - y,
            w.title
        ));
    }
    if s.is_empty() {
        s.push_str("no visible window\n");
    }
    s
}

fn activate(query: &str) -> Result<String, String> {
    let wins = top_windows();
    let q = query.trim();
    let target = if let Some(hex) = q.strip_prefix("0x") {
        let h = usize::from_str_radix(hex, 16).map_err(|_| format!("bad window handle {q:?}"))?;
        wins.iter().find(|w| w.hwnd as usize == h)
    } else {
        let ql = q.to_lowercase();
        wins.iter().find(|w| w.title.to_lowercase().contains(&ql))
    }
    .ok_or_else(|| format!("no visible window matches {q:?}"))?;
    let hwnd = target.hwnd;
    unsafe {
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }
        // Foreground lock: only the process that received the last input
        // may change the foreground window. A synthetic Alt press makes this
        // process the last input source.
        let _ = send_inputs(&[vk_inputs(VK_MENU, false), vk_inputs(VK_MENU, true)]);
        SetForegroundWindow(hwnd);
        BringWindowToTop(hwnd);
    }
    sleep(Duration::from_millis(150));
    if unsafe { GetForegroundWindow() } != hwnd {
        return Err(format!(
            "window {:?} did not come to the foreground (click it instead)",
            target.title
        ));
    }
    Ok(format!(
        "activated 0x{:x} {:?}",
        hwnd as usize, target.title
    ))
}
