//! Desktop messages (screen capture and input), exchanged with the desktop
//! agent on its own pair of transport files. See `docs/protocol.md`.
//!
//! Coordinates are always expressed in the *logical* screen space: the
//! sandbox screen scaled down to the configured width (aspect ratio kept,
//! never scaled up). Screenshots are taken in that space too, so a position
//! read on a screenshot can be sent back as is.
//!
//! A screenshot does not travel in the transport file: the agent writes it
//! to its own file in `rx\shots\` and the result only carries its name, size
//! and SHA-256 (see [`ImageFile`]). The transport file then no longer fills
//! up with images.

use super::frame::{FrameError, PayloadReader, put_string};
use crate::sha256::DIGEST_LEN;

/// Default logical screen width (`start --desktop-width`).
pub const DEFAULT_DESKTOP_WIDTH: u32 = 1280;
pub const MAX_TYPE_TEXT: usize = 16 * 1024;
pub const MAX_WINDOW_QUERY: usize = 256;
pub const MAX_KEYS: usize = 6;
pub const MAX_RESULT_TEXT: usize = 64 * 1024;
/// Upper bound of one encoded screenshot accepted by the host.
pub const MAX_IMAGE_BYTES: u32 = 64 * 1024 * 1024;
pub const MAX_IMAGE_DIM: u32 = 16 * 1024;
/// Sub-folder of the session `rx\` folder that receives the screenshot
/// files.
pub const SHOTS_DIR: &str = "shots";
/// Random part of a screenshot file name, in bytes (hex in the name).
pub const IMAGE_ID_LEN: usize = 16;
/// Longest screenshot file name accepted in a result.
pub const MAX_IMAGE_NAME: usize = 64;
/// Largest absolute coordinate accepted in a request.
pub const MAX_COORD: i32 = 1 << 20;
pub const MAX_SCROLL: i32 = 100;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Png = 0,
    Jpeg = 1,
}

impl ImageFormat {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Png),
            1 => Some(Self::Jpeg),
            _ => None,
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
        }
    }

    /// Does `data` start with the signature of this format?
    pub fn matches(self, data: &[u8]) -> bool {
        match self {
            Self::Png => data.starts_with(b"\x89PNG\r\n\x1a\n"),
            Self::Jpeg => data.starts_with(&[0xFF, 0xD8, 0xFF]),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left = 0,
    Right = 1,
    Middle = 2,
}

impl MouseButton {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Left),
            1 => Some(Self::Right),
            2 => Some(Self::Middle),
            _ => None,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            "middle" => Some(Self::Middle),
            _ => None,
        }
    }
}

/// Request sent by the host (message type `DesktopRequest`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopRequest {
    /// Screen size, logical size, cursor, input desktop, foreground window.
    Info,
    Screenshot {
        format: ImageFormat,
        /// JPEG quality 1..=100 (ignored for PNG).
        quality: u8,
    },
    Move {
        x: i32,
        y: i32,
    },
    Click {
        x: i32,
        y: i32,
        button: MouseButton,
        /// 1..=3 (double / triple click).
        count: u8,
    },
    Drag {
        from: (i32, i32),
        to: (i32, i32),
        button: MouseButton,
    },
    Scroll {
        x: i32,
        y: i32,
        /// Wheel notches: positive = down (or right), negative = up (or left).
        amount: i32,
        horizontal: bool,
    },
    /// Unicode text typed with `SendInput` (`\n` = Enter, `\t` = Tab).
    Type(String),
    /// Virtual-key codes pressed in order and released in reverse order.
    Key(Vec<u16>),
    /// Visible top-level windows.
    Windows,
    /// Bring a window to the foreground: title substring (case-insensitive)
    /// or `0x...` window handle as listed by `Windows`.
    Activate(String),
}

const OP_INFO: u8 = 1;
const OP_SCREENSHOT: u8 = 2;
const OP_MOVE: u8 = 3;
const OP_CLICK: u8 = 4;
const OP_DRAG: u8 = 5;
const OP_SCROLL: u8 = 6;
const OP_TYPE: u8 = 7;
const OP_KEY: u8 = 8;
const OP_WINDOWS: u8 = 9;
const OP_ACTIVATE: u8 = 10;

fn put_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn coord(r: &mut PayloadReader<'_>) -> Result<i32, FrameError> {
    let v = r.i32()?;
    if !(-MAX_COORD..=MAX_COORD).contains(&v) {
        return Err(FrameError::InvalidPayload("coordinate out of range"));
    }
    Ok(v)
}

fn zero(r: &mut PayloadReader<'_>, n: usize) -> Result<(), FrameError> {
    if r.bytes(n)?.iter().any(|&b| b != 0) {
        return Err(FrameError::InvalidPayload("reserved bytes set"));
    }
    Ok(())
}

impl DesktopRequest {
    pub fn op_name(&self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Screenshot { .. } => "screenshot",
            Self::Move { .. } => "move",
            Self::Click { .. } => "click",
            Self::Drag { .. } => "drag",
            Self::Scroll { .. } => "scroll",
            Self::Type(_) => "type",
            Self::Key(_) => "key",
            Self::Windows => "windows",
            Self::Activate(_) => "activate",
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(32);
        let op = match self {
            Self::Info => OP_INFO,
            Self::Screenshot { .. } => OP_SCREENSHOT,
            Self::Move { .. } => OP_MOVE,
            Self::Click { .. } => OP_CLICK,
            Self::Drag { .. } => OP_DRAG,
            Self::Scroll { .. } => OP_SCROLL,
            Self::Type(_) => OP_TYPE,
            Self::Key(_) => OP_KEY,
            Self::Windows => OP_WINDOWS,
            Self::Activate(_) => OP_ACTIVATE,
        };
        out.extend_from_slice(&[op, 0, 0, 0]);
        match self {
            Self::Info | Self::Windows => {}
            Self::Screenshot { format, quality } => {
                out.extend_from_slice(&[*format as u8, *quality, 0, 0]);
            }
            Self::Move { x, y } => {
                put_i32(&mut out, *x);
                put_i32(&mut out, *y);
            }
            Self::Click {
                x,
                y,
                button,
                count,
            } => {
                put_i32(&mut out, *x);
                put_i32(&mut out, *y);
                out.extend_from_slice(&[*button as u8, *count, 0, 0]);
            }
            Self::Drag { from, to, button } => {
                for v in [from.0, from.1, to.0, to.1] {
                    put_i32(&mut out, v);
                }
                out.extend_from_slice(&[*button as u8, 0, 0, 0]);
            }
            Self::Scroll {
                x,
                y,
                amount,
                horizontal,
            } => {
                put_i32(&mut out, *x);
                put_i32(&mut out, *y);
                put_i32(&mut out, *amount);
                out.extend_from_slice(&[u8::from(*horizontal), 0, 0, 0]);
            }
            Self::Type(s) | Self::Activate(s) => put_string(&mut out, s),
            Self::Key(keys) => {
                out.extend_from_slice(&[keys.len() as u8, 0]);
                for k in keys {
                    out.extend_from_slice(&k.to_le_bytes());
                }
            }
        }
        out
    }

    pub fn decode(p: &[u8]) -> Result<Self, FrameError> {
        let mut r = PayloadReader::new(p);
        let op = r.u8()?;
        zero(&mut r, 3)?;
        let req = match op {
            OP_INFO => Self::Info,
            OP_WINDOWS => Self::Windows,
            OP_SCREENSHOT => {
                let format = ImageFormat::from_u8(r.u8()?)
                    .ok_or(FrameError::InvalidPayload("unknown image format"))?;
                let quality = r.u8()?;
                if !(1..=100).contains(&quality) {
                    return Err(FrameError::InvalidPayload("quality must be 1..=100"));
                }
                zero(&mut r, 2)?;
                Self::Screenshot { format, quality }
            }
            OP_MOVE => Self::Move {
                x: coord(&mut r)?,
                y: coord(&mut r)?,
            },
            OP_CLICK => {
                let (x, y) = (coord(&mut r)?, coord(&mut r)?);
                let button = MouseButton::from_u8(r.u8()?)
                    .ok_or(FrameError::InvalidPayload("unknown mouse button"))?;
                let count = r.u8()?;
                if !(1..=3).contains(&count) {
                    return Err(FrameError::InvalidPayload("click count must be 1..=3"));
                }
                zero(&mut r, 2)?;
                Self::Click {
                    x,
                    y,
                    button,
                    count,
                }
            }
            OP_DRAG => {
                let from = (coord(&mut r)?, coord(&mut r)?);
                let to = (coord(&mut r)?, coord(&mut r)?);
                let button = MouseButton::from_u8(r.u8()?)
                    .ok_or(FrameError::InvalidPayload("unknown mouse button"))?;
                zero(&mut r, 3)?;
                Self::Drag { from, to, button }
            }
            OP_SCROLL => {
                let (x, y) = (coord(&mut r)?, coord(&mut r)?);
                let amount = r.i32()?;
                if amount == 0 || !(-MAX_SCROLL..=MAX_SCROLL).contains(&amount) {
                    return Err(FrameError::InvalidPayload("scroll amount must be 1..=100"));
                }
                let horizontal = match r.u8()? {
                    0 => false,
                    1 => true,
                    _ => return Err(FrameError::InvalidPayload("bad scroll direction")),
                };
                zero(&mut r, 3)?;
                Self::Scroll {
                    x,
                    y,
                    amount,
                    horizontal,
                }
            }
            OP_TYPE => {
                let s = r.string(MAX_TYPE_TEXT)?;
                if s.is_empty() {
                    return Err(FrameError::InvalidPayload("empty text"));
                }
                Self::Type(s)
            }
            OP_ACTIVATE => {
                let s = r.string(MAX_WINDOW_QUERY)?;
                if s.trim().is_empty() {
                    return Err(FrameError::InvalidPayload("empty window query"));
                }
                Self::Activate(s)
            }
            OP_KEY => {
                let n = r.u8()? as usize;
                zero(&mut r, 1)?;
                if n == 0 || n > MAX_KEYS {
                    return Err(FrameError::InvalidPayload("bad key count"));
                }
                let mut keys = Vec::with_capacity(n);
                for _ in 0..n {
                    let k = r.u16()?;
                    if !(1..=254).contains(&k) {
                        return Err(FrameError::InvalidPayload("virtual-key code out of range"));
                    }
                    keys.push(k);
                }
                Self::Key(keys)
            }
            _ => return Err(FrameError::InvalidPayload("unknown desktop operation")),
        };
        r.finish()?;
        Ok(req)
    }
}

/// Metadata of a screenshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageInfo {
    pub format: ImageFormat,
    pub width: u32,
    pub height: u32,
    pub screen_width: u32,
    pub screen_height: u32,
    /// Size of the encoded image in bytes (the size of its file).
    pub data_len: u32,
}

/// A screenshot written by the agent to `rx\shots\<name>`. The host opens
/// only this name, checks it is a plain file of `info.data_len` bytes with
/// this SHA-256 and the signature of `info.format`, then deletes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageFile {
    pub info: ImageInfo,
    /// File name in [`SHOTS_DIR`], checked by [`check_image_file_name`].
    pub name: String,
    pub sha256: [u8; DIGEST_LEN],
}

/// File name of a screenshot: the id in lowercase hex and the extension of
/// the format, for example `0f3a...9c.png`.
pub fn image_file_name(id: &[u8; IMAGE_ID_LEN], format: ImageFormat) -> String {
    format!("{}.{}", crate::sha256::to_hex(id), format.extension())
}

/// Accept only names [`image_file_name`] can produce for `format`: exactly
/// `2 * IMAGE_ID_LEN` lowercase hex digits, a dot and the extension. No path
/// separator, drive, stream (`:`), wildcard, reserved device name or
/// trailing dot or space can get through.
pub fn check_image_file_name(name: &str, format: ImageFormat) -> Result<(), &'static str> {
    let (id, ext) = name.split_once('.').ok_or("no extension")?;
    if ext != format.extension() {
        return Err("extension does not match the image format");
    }
    if id.len() != 2 * IMAGE_ID_LEN {
        return Err("bad id length");
    }
    if !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err("id is not lowercase hex");
    }
    Ok(())
}

/// Final answer to a request (message type `DesktopResult`). Failures are
/// reported with an `Error` frame (`DesktopFailed`) on the request stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopResult {
    Text(String),
    Image(ImageFile),
}

const RESULT_TEXT: u8 = 0;
// 1 was the screenshot sent in `DesktopData` frames (before #5): refused.
const RESULT_IMAGE_FILE: u8 = 2;

impl DesktopResult {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(32);
        match self {
            Self::Text(t) => {
                out.extend_from_slice(&[RESULT_TEXT, 0, 0, 0]);
                out.extend_from_slice(super::frame::truncate_utf8(t, MAX_RESULT_TEXT).as_bytes());
            }
            Self::Image(f) => {
                let i = &f.info;
                out.extend_from_slice(&[RESULT_IMAGE_FILE, 0, 0, 0]);
                out.extend_from_slice(&[i.format as u8, 0, 0, 0]);
                for v in [
                    i.width,
                    i.height,
                    i.screen_width,
                    i.screen_height,
                    i.data_len,
                ] {
                    out.extend_from_slice(&v.to_le_bytes());
                }
                out.extend_from_slice(&f.sha256);
                put_string(&mut out, &f.name);
            }
        }
        out
    }

    pub fn decode(p: &[u8]) -> Result<Self, FrameError> {
        let mut r = PayloadReader::new(p);
        let kind = r.u8()?;
        zero(&mut r, 3)?;
        match kind {
            RESULT_TEXT => {
                let t = r.rest();
                if t.len() > MAX_RESULT_TEXT {
                    return Err(FrameError::InvalidPayload("result text too long"));
                }
                Ok(Self::Text(String::from_utf8_lossy(t).into_owned()))
            }
            RESULT_IMAGE_FILE => {
                let format = ImageFormat::from_u8(r.u8()?)
                    .ok_or(FrameError::InvalidPayload("unknown image format"))?;
                zero(&mut r, 3)?;
                let info = ImageInfo {
                    format,
                    width: r.u32()?,
                    height: r.u32()?,
                    screen_width: r.u32()?,
                    screen_height: r.u32()?,
                    data_len: r.u32()?,
                };
                let sha256: [u8; DIGEST_LEN] = r
                    .bytes(DIGEST_LEN)?
                    .try_into()
                    .map_err(|_| FrameError::InvalidPayload("truncated payload"))?;
                let name = r.string(MAX_IMAGE_NAME)?;
                r.finish()?;
                let dims = [
                    info.width,
                    info.height,
                    info.screen_width,
                    info.screen_height,
                ];
                if dims.iter().any(|&d| d == 0 || d > MAX_IMAGE_DIM) {
                    return Err(FrameError::InvalidPayload("bad image dimensions"));
                }
                if info.data_len == 0 || info.data_len > MAX_IMAGE_BYTES {
                    return Err(FrameError::InvalidPayload("bad image size"));
                }
                check_image_file_name(&name, format).map_err(FrameError::InvalidPayload)?;
                Ok(Self::Image(ImageFile { info, name, sha256 }))
            }
            _ => Err(FrameError::InvalidPayload("unknown result kind")),
        }
    }
}

/// Logical screen size for a physical size and a maximum logical width
/// (aspect ratio kept, never scaled up).
pub fn logical_size(screen_w: u32, screen_h: u32, max_width: u32) -> (u32, u32) {
    if screen_w == 0 || screen_h == 0 {
        return (0, 0);
    }
    let w = screen_w.min(max_width.max(1));
    let h = ((screen_h as u64 * w as u64 + screen_w as u64 / 2) / screen_w as u64).max(1);
    (w, h as u32)
}

/// Map a logical coordinate to the physical screen (`logical` -> `physical`
/// along one axis), rounding to the nearest pixel and clamping to the screen.
pub fn to_physical(v: i32, logical: u32, physical: u32) -> i32 {
    if logical == 0 || physical == 0 {
        return 0;
    }
    let p = (v as i64 * physical as i64 + logical as i64 / 2) / logical as i64;
    p.clamp(0, physical as i64 - 1) as i32
}

// ---------------------------------------------------------------------------
// Key combinations
// ---------------------------------------------------------------------------

/// Parse a key combination such as `ctrl+shift+esc`, `alt+f4`, `win+r`,
/// `enter` or `0x2C` into virtual-key codes.
pub fn parse_key_combo(s: &str) -> Result<Vec<u16>, String> {
    let parts: Vec<&str> = s.split('+').map(str::trim).collect();
    if parts.is_empty() || parts.iter().any(|p| p.is_empty()) {
        return Err(format!("invalid key combination {s:?}"));
    }
    if parts.len() > MAX_KEYS {
        return Err(format!("at most {MAX_KEYS} keys in a combination"));
    }
    let mut keys = Vec::with_capacity(parts.len());
    for p in parts {
        let vk = key_code(p).ok_or_else(|| format!("unknown key {p:?}"))?;
        if keys.contains(&vk) {
            return Err(format!("key {p:?} repeated"));
        }
        keys.push(vk);
    }
    Ok(keys)
}

fn key_code(name: &str) -> Option<u16> {
    let n = name.to_ascii_lowercase();
    if let Some(hex) = n.strip_prefix("0x") {
        return u16::from_str_radix(hex, 16)
            .ok()
            .filter(|v| (1..=254).contains(v));
    }
    if n.len() == 1 {
        let c = n.as_bytes()[0];
        return match c {
            b'a'..=b'z' => Some((c - b'a' + b'A') as u16),
            b'0'..=b'9' => Some(c as u16),
            _ => None,
        };
    }
    if let Some(f) = n.strip_prefix('f')
        && let Ok(i) = f.parse::<u16>()
    {
        return (1..=24).contains(&i).then_some(0x70 + i - 1);
    }
    Some(match n.as_str() {
        "ctrl" | "control" => 0x11,
        "shift" => 0x10,
        "alt" => 0x12,
        "win" | "windows" | "meta" | "super" | "cmd" => 0x5B,
        "enter" | "return" => 0x0D,
        "esc" | "escape" => 0x1B,
        "tab" => 0x09,
        "space" => 0x20,
        "backspace" => 0x08,
        "delete" | "del" => 0x2E,
        "insert" | "ins" => 0x2D,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" => 0x22,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "printscreen" | "prtsc" => 0x2C,
        "capslock" => 0x14,
        "menu" | "apps" => 0x5D,
        _ => return None,
    })
}

/// Keys that need `KEYEVENTF_EXTENDEDKEY` when injected (navigation block,
/// right-hand modifiers, Windows and menu keys...).
pub fn is_extended_key(vk: u16) -> bool {
    matches!(
        vk,
        0x21..=0x28 | 0x2C | 0x2D | 0x2E | 0x5B | 0x5C | 0x5D | 0x6F | 0x90 | 0xA3 | 0xA5
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_round_trip() {
        let reqs = [
            DesktopRequest::Info,
            DesktopRequest::Windows,
            DesktopRequest::Screenshot {
                format: ImageFormat::Jpeg,
                quality: 80,
            },
            DesktopRequest::Move { x: 10, y: -3 },
            DesktopRequest::Click {
                x: 1,
                y: 2,
                button: MouseButton::Right,
                count: 2,
            },
            DesktopRequest::Drag {
                from: (1, 2),
                to: (300, 400),
                button: MouseButton::Left,
            },
            DesktopRequest::Scroll {
                x: 5,
                y: 6,
                amount: -3,
                horizontal: true,
            },
            DesktopRequest::Type("héllo\n".into()),
            DesktopRequest::Key(vec![0x11, 0x41]),
            DesktopRequest::Activate("Setup".into()),
        ];
        for r in reqs {
            assert_eq!(DesktopRequest::decode(&r.encode()).unwrap(), r);
        }
    }

    #[test]
    fn invalid_requests_are_rejected() {
        let bad = |r: DesktopRequest| DesktopRequest::decode(&r.encode()).is_err();
        assert!(bad(DesktopRequest::Click {
            x: 0,
            y: 0,
            button: MouseButton::Left,
            count: 4
        }));
        assert!(bad(DesktopRequest::Scroll {
            x: 0,
            y: 0,
            amount: 0,
            horizontal: false
        }));
        assert!(bad(DesktopRequest::Move {
            x: MAX_COORD + 1,
            y: 0
        }));
        assert!(bad(DesktopRequest::Type(String::new())));
        assert!(bad(DesktopRequest::Type("x".repeat(MAX_TYPE_TEXT + 1))));
        assert!(bad(DesktopRequest::Key(vec![])));
        assert!(bad(DesktopRequest::Key(vec![0x41; MAX_KEYS + 1])));
        assert!(bad(DesktopRequest::Key(vec![0])));
        assert!(bad(DesktopRequest::Activate("  ".into())));
        // Unknown op, reserved bytes, trailing bytes.
        assert!(DesktopRequest::decode(&[99, 0, 0, 0]).is_err());
        assert!(DesktopRequest::decode(&[1, 1, 0, 0]).is_err());
        assert!(DesktopRequest::decode(&[1, 0, 0, 0, 0]).is_err());
        let mut p = DesktopRequest::Screenshot {
            format: ImageFormat::Png,
            quality: 50,
        }
        .encode();
        p[4] = 7;
        assert!(DesktopRequest::decode(&p).is_err());
    }

    fn sample_image() -> ImageFile {
        ImageFile {
            info: ImageInfo {
                format: ImageFormat::Png,
                width: 1280,
                height: 520,
                screen_width: 2736,
                screen_height: 1111,
                data_len: 12345,
            },
            name: image_file_name(&[0xab; IMAGE_ID_LEN], ImageFormat::Png),
            sha256: [7; DIGEST_LEN],
        }
    }

    #[test]
    fn results_round_trip_and_validate() {
        let img = sample_image();
        for r in [
            DesktopResult::Text("ok".into()),
            DesktopResult::Image(img.clone()),
        ] {
            assert_eq!(DesktopResult::decode(&r.encode()).unwrap(), r);
        }
        let with = |f: &dyn Fn(&mut ImageFile)| {
            let mut i = img.clone();
            f(&mut i);
            DesktopResult::decode(&DesktopResult::Image(i).encode())
        };
        assert!(with(&|i| i.info.data_len = MAX_IMAGE_BYTES + 1).is_err());
        assert!(with(&|i| i.info.data_len = 0).is_err());
        assert!(with(&|i| i.info.width = 0).is_err());
        assert!(with(&|i| i.name = "../x.png".into()).is_err());
        assert!(with(&|i| i.info.format = ImageFormat::Jpeg).is_err());
        assert!(with(&|i| i.name = "a".repeat(MAX_IMAGE_NAME + 1)).is_err());
        // Old in-band image result (kind 1), unknown kind, truncated hash.
        let mut old = DesktopResult::Image(img.clone()).encode();
        old[0] = 1;
        assert!(DesktopResult::decode(&old).is_err());
        assert!(DesktopResult::decode(&[3, 0, 0, 0]).is_err());
        let full = DesktopResult::Image(img).encode();
        assert!(DesktopResult::decode(&full[..4 + 4 + 20 + 10]).is_err());
        let mut trailing = full.clone();
        trailing.push(0);
        assert!(DesktopResult::decode(&trailing).is_err());
    }

    #[test]
    fn image_file_names() {
        let id = [0x0f; IMAGE_ID_LEN];
        let png = image_file_name(&id, ImageFormat::Png);
        assert_eq!(png, format!("{}.png", "0f".repeat(IMAGE_ID_LEN)));
        check_image_file_name(&png, ImageFormat::Png).unwrap();
        let jpg = image_file_name(&id, ImageFormat::Jpeg);
        assert!(jpg.ends_with(".jpg"));
        check_image_file_name(&jpg, ImageFormat::Jpeg).unwrap();

        let hex = "0f".repeat(IMAGE_ID_LEN);
        let bad = [
            String::new(),
            hex.clone(),                                     // no extension
            format!("{hex}.jpg"),                            // wrong extension for PNG
            format!("{hex}.PNG"),                            // case
            format!("{hex}.png."),                           // trailing dot
            format!("{hex}.png "),                           // trailing space
            format!("{hex}.png:stream"),                     // alternate data stream
            format!("{hex}.tmp"),                            // temporary name
            format!("{}.png", "0F".repeat(IMAGE_ID_LEN)),    // upper case hex
            format!("{}.png", &hex[1..]),                    // too short
            format!("{hex}0.png"),                           // too long
            format!("..\\{}.png", &hex[3..]),                // separator
            format!("{}/.png", &hex[1..]),                   // separator
            format!("C:{}.png", &hex[2..]),                  // drive
            format!("{}*.png", &hex[1..]),                   // wildcard
            format!("{}.png", "g".repeat(2 * IMAGE_ID_LEN)), // not hex
            "nul.png".into(),
            "con".into(),
        ];
        for name in bad {
            assert!(
                check_image_file_name(&name, ImageFormat::Png).is_err(),
                "{name:?} accepted"
            );
        }
    }

    #[test]
    fn logical_space() {
        assert_eq!(logical_size(2736, 1111, 1280), (1280, 520));
        assert_eq!(logical_size(1024, 768, 1280), (1024, 768));
        assert_eq!(to_physical(0, 1280, 2736), 0);
        assert_eq!(to_physical(640, 1280, 2736), 1368);
        assert_eq!(to_physical(1279, 1280, 2736), 2734);
        assert_eq!(to_physical(5000, 1280, 2736), 2735);
        assert_eq!(to_physical(-5, 1280, 2736), 0);
    }

    #[test]
    fn key_combinations() {
        assert_eq!(
            parse_key_combo("ctrl+shift+esc").unwrap(),
            [0x11, 0x10, 0x1B]
        );
        assert_eq!(parse_key_combo("Alt+F4").unwrap(), [0x12, 0x73]);
        assert_eq!(parse_key_combo("win+r").unwrap(), [0x5B, 0x52]);
        assert_eq!(parse_key_combo("enter").unwrap(), [0x0D]);
        assert_eq!(parse_key_combo("0x2c").unwrap(), [0x2C]);
        assert_eq!(parse_key_combo("f24").unwrap(), [0x87]);
        assert!(parse_key_combo("f25").is_err());
        assert!(parse_key_combo("ctrl+").is_err());
        assert!(parse_key_combo("ctrl+ctrl").is_err());
        assert!(parse_key_combo("hyper").is_err());
        assert!(parse_key_combo("0x00").is_err());
    }
}
