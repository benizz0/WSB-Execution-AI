//! `get`: bring a sandbox file back to a host quarantine folder.
//!
//! The guest agent (`wsb-agent export-file`) copies the file into a new
//! transfer folder of `rx\out` under a temporary name, renames it, then
//! announces its size and SHA-256. Everything in `rx\` is written by the
//! sandbox, so the host trusts none of it:
//! - the transfer folder and the name are chosen by the host, never read
//!   from the sandbox; the name must pass [`validate_name`];
//! - an announced size over the limit is refused before anything is opened;
//! - `rx\out` and the transfer folder must be plain directories, held so
//!   they cannot be swapped for a junction; the file is opened without
//!   following a reparse point, must be a plain file with a single link and
//!   exactly the announced size, and nobody can write it while it is read;
//! - only its main data stream is copied, into a new folder of
//!   `<home>\quarantine\<session>-get`, hashed on the way and compared with
//!   the announcement; alternate streams, attributes and timestamps set in
//!   the sandbox are not carried over;
//! - the file in `rx\out` is then deleted through the same handle, whether
//!   the checks passed or not.
//!
//! The host never runs or opens the received file for anything but this
//! copy. The copy is marked as coming from the Internet zone
//! (`Zone.Identifier`), so Windows warns before running it. It leaves the
//! quarantine only toward a folder the host caller names ([`release`]).

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, MOVEFILE_COPY_ALLOWED, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

use super::announced;
use super::staging::validate_name;
use crate::sha256::{DIGEST_LEN, Sha256, to_hex};
use crate::win;

/// Default size limit of one received file (`get --max-size`).
pub const DEFAULT_MAX_GET_SIZE: u64 = 1024 * 1024 * 1024;
/// Temporary name of a copy in its quarantine folder.
const TEMP_NAME: &str = "~wsb-get.tmp";
/// Mark of the Web written on every received file.
const ZONE_IDENTIFIER: &[u8] = b"[ZoneTransfer]\r\nZoneId=3\r\n";
/// Wait for the announced file to open. The agent renames it before
/// announcing it and guest writes show on the host within milliseconds
/// (spike #4): this only absorbs a slow disk.
const OPEN_TIMEOUT: Duration = Duration::from_secs(2);
const COPY_CHUNK: usize = 1024 * 1024;

/// File name of a guest path: its last component (after `\` or `/`), which
/// must pass [`validate_name`].
pub fn guest_file_name(guest_path: &str) -> Result<String, String> {
    let name = guest_path.rsplit(['\\', '/']).next().unwrap_or(guest_path);
    validate_name(name).map_err(|e| format!("{e} (last part of {guest_path:?})"))?;
    Ok(name.to_string())
}

/// New transfer folder name, unique for this host process and time.
pub fn new_transfer_id() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format!(
        "g-{:x}-{:x}-{:08x}-{}",
        now.as_secs(),
        std::process::id(),
        now.subsec_nanos(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Size and hash announced by `wsb-agent export-file`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Announced {
    pub size: u64,
    pub sha256: [u8; DIGEST_LEN],
}

/// Parse the announcement line `ok <size> <sha256>` (sandbox output).
pub fn parse_announce(line: &str) -> Result<Announced, String> {
    let bad = || "unexpected answer from the sandbox".to_string();
    let mut parts = line.trim_end().split(' ');
    if parts.next() != Some("ok") {
        return Err(bad());
    }
    let size = parts
        .next()
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(bad)?;
    let hex = parts
        .next()
        .filter(|h| h.len() == 2 * DIGEST_LEN)
        .ok_or_else(bad)?;
    if parts.next().is_some() {
        return Err(bad());
    }
    let mut sha256 = [0u8; DIGEST_LEN];
    for (i, byte) in sha256.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(2 * i..2 * i + 2).ok_or_else(bad)?, 16)
            .map_err(|_| bad())?;
    }
    Ok(Announced { size, sha256 })
}

/// Limits of one `get`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GetLimits {
    /// Largest accepted file.
    pub max_size: u64,
    /// Free space that must remain on the volume of the quarantine folder
    /// once the file is copied (the disk guard's minimum).
    pub min_free_space: u64,
}

/// A file copied into the quarantine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Received {
    pub path: PathBuf,
    pub size: u64,
    pub sha256: [u8; DIGEST_LEN],
}

/// Create `dir` if needed and check it is a plain folder (host side: only
/// the host writes under the bridge home).
fn ensure_plain_dir(dir: &Path) -> Result<(), String> {
    match fs::create_dir(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("create {}: {e}", dir.display())),
    }
    let md = fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if !md.is_dir() || md.file_type().is_symlink() {
        return Err(format!("{}: not a plain folder", dir.display()));
    }
    Ok(())
}

/// Copy exactly `size` bytes from `src` into the new file `dest`, hashing
/// them; fails if `src` holds more or less.
fn copy_exact(src: &mut File, dest: &Path, size: u64) -> Result<[u8; DIGEST_LEN], String> {
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .map_err(|e| format!("create {}: {e}", dest.display()))?;
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; COPY_CHUNK];
    let mut total = 0u64;
    let mut limited = src.take(size + 1);
    loop {
        let n = limited.read(&mut buf).map_err(|e| format!("read: {e}"))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > size {
            return Err("longer than announced".into());
        }
        hash.update(&buf[..n]);
        out.write_all(&buf[..n])
            .map_err(|e| format!("write {}: {e}", dest.display()))?;
    }
    if total != size {
        return Err(format!("read {total} bytes, announced {size}"));
    }
    out.sync_all()
        .map_err(|e| format!("flush {}: {e}", dest.display()))?;
    Ok(hash.finish())
}

/// SHA-256 of a host file.
fn hash_file(path: &Path) -> Result<[u8; DIGEST_LEN], String> {
    let mut f = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; COPY_CHUNK];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        if n == 0 {
            return Ok(hash.finish());
        }
        hash.update(&buf[..n]);
    }
}

/// Mark `path` as downloaded from the Internet zone.
fn mark_of_the_web(path: &Path) -> Result<(), String> {
    let mut ads = path.as_os_str().to_owned();
    ads.push(":Zone.Identifier");
    fs::write(&ads, ZONE_IDENTIFIER)
        .map_err(|e| format!("{}: Zone.Identifier: {e}", path.display()))
}

/// Check the open announced file and copy it into `dest_dir\name`.
fn check_and_copy(
    f: &mut File,
    ann: &Announced,
    dest_dir: &Path,
    name: &str,
    min_free_space: u64,
) -> Result<PathBuf, String> {
    let meta = win::file_info(f).map_err(|e| e.to_string())?;
    if meta.is_reparse_point() || meta.attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        return Err("not a plain file".into());
    }
    if meta.links != 1 {
        return Err(format!("{} hard links", meta.links));
    }
    if meta.size != ann.size {
        return Err(format!(
            "size {} differs from the announced {}",
            meta.size, ann.size
        ));
    }
    let free = win::free_space(dest_dir.parent().unwrap_or(dest_dir))
        .map_err(|e| format!("cannot read free space of the quarantine folder: {e}"))?;
    if free < ann.size.saturating_add(min_free_space) {
        return Err(format!(
            "not enough host free space: {free} bytes free, {} needed plus the minimum of {min_free_space} bytes",
            ann.size
        ));
    }
    fs::create_dir(dest_dir).map_err(|e| format!("create {}: {e}", dest_dir.display()))?;
    let tmp = dest_dir.join(TEMP_NAME);
    let dest = dest_dir.join(name);
    let done = copy_exact(f, &tmp, ann.size).and_then(|sha| {
        if sha != ann.sha256 {
            return Err("SHA-256 differs from the announced one".into());
        }
        fs::rename(&tmp, &dest).map_err(|e| format!("rename to {}: {e}", dest.display()))?;
        mark_of_the_web(&dest)
    });
    if let Err(e) = done {
        let _ = fs::remove_file(&tmp);
        let _ = fs::remove_file(&dest);
        let _ = fs::remove_dir(dest_dir);
        return Err(e);
    }
    Ok(dest)
}

/// Take the file announced as `out\transfer\name` (`out` is `rx\out` of
/// the session) into `quarantine\transfer\name`.
///
/// `quarantine` is the `get` folder of the session in the bridge home; it
/// and its parent are created if needed. On success the file is gone from
/// `rx\out`; on error nothing is left in the quarantine. See the module
/// documentation for the checks.
pub fn take_into_quarantine(
    out: &Path,
    transfer: &str,
    name: &str,
    ann: &Announced,
    quarantine: &Path,
    limits: GetLimits,
) -> Result<Received, String> {
    validate_name(name)?;
    validate_name(transfer).map_err(|e| format!("transfer folder: {e}"))?;
    if ann.size > limits.max_size {
        return Err(format!(
            "announced size {} is above the limit of {} bytes (--max-size)",
            ann.size, limits.max_size
        ));
    }
    let transfer_dir = out.join(transfer);
    let received = {
        let _out_pin =
            announced::pin_plain_dir(out).map_err(|e| format!("{}: {e}", out.display()))?;
        let _transfer_pin = announced::pin_plain_dir(&transfer_dir)
            .map_err(|e| format!("{}: {e}", transfer_dir.display()))?;
        let path = transfer_dir.join(name);
        let mut f = announced::open_announced(&path, OPEN_TIMEOUT)
            .map_err(|e| format!("{}: cannot open: {e}", path.display()))?;
        let copied = quarantine
            .parent()
            .map_or(Ok(()), ensure_plain_dir)
            .and_then(|()| ensure_plain_dir(quarantine))
            .and_then(|()| {
                check_and_copy(
                    &mut f,
                    ann,
                    &quarantine.join(transfer),
                    name,
                    limits.min_free_space,
                )
            });
        let removed = announced::delete_open_file(&f);
        drop(f);
        let dest = copied.map_err(|e| format!("{}: {e}", path.display()))?;
        if let Err(e) = removed {
            // The copy is good; the file only counts against the disk guard
            // until the session is stopped and its folder removed.
            eprintln!("wsb-bridge: cannot remove {}: {e}", path.display());
        }
        Received {
            path: dest,
            size: ann.size,
            sha256: ann.sha256,
        }
    };
    // Pins released: remove the transfer folder if the sandbox left nothing
    // else in it (never recursively; a link is removed as a link).
    let _ = fs::remove_dir(&transfer_dir);
    Ok(received)
}

fn wide(p: &Path) -> Vec<u16> {
    OsStr::new(p)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Move a quarantined file into `host_dir`, a folder named by the host
/// caller. An existing file is never replaced. The moved file keeps its
/// Internet zone mark and must still have the SHA-256 it was received with;
/// its empty quarantine folder is removed.
pub fn release(received: &Received, host_dir: &Path) -> Result<PathBuf, String> {
    let md = fs::metadata(host_dir).map_err(|e| format!("{}: {e}", host_dir.display()))?;
    if !md.is_dir() {
        return Err(format!("{}: not a folder", host_dir.display()));
    }
    let name = received
        .path
        .file_name()
        .ok_or("the quarantined file has no name")?;
    let dest = host_dir.join(name);
    // No MOVEFILE_REPLACE_EXISTING: fails if `dest` exists.
    let ok = unsafe {
        MoveFileExW(
            wide(&received.path).as_ptr(),
            wide(&dest).as_ptr(),
            MOVEFILE_COPY_ALLOWED | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        return Err(format!(
            "move to {}: {} (the file stays in {})",
            dest.display(),
            io::Error::last_os_error(),
            received.path.display()
        ));
    }
    if let Some(dir) = received.path.parent() {
        let _ = fs::remove_dir(dir);
    }
    if hash_file(&dest)? != received.sha256 {
        return Err(format!(
            "{}: SHA-256 changed while it was moved ({} expected)",
            dest.display(),
            to_hex(&received.sha256)
        ));
    }
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    const NO_LIMIT: GetLimits = GetLimits {
        max_size: u64::MAX,
        min_free_space: 0,
    };

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("wsbb-get-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("rx").join("out")).unwrap();
        d
    }

    /// Write `data` as the agent does and return its announcement.
    fn publish(d: &Path, transfer: &str, name: &str, data: &[u8]) -> Announced {
        let dir = d.join("rx").join("out").join(transfer);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(name), data).unwrap();
        Announced {
            size: data.len() as u64,
            sha256: crate::sha256::digest(data),
        }
    }

    fn take(d: &Path, transfer: &str, name: &str, ann: &Announced) -> Result<Received, String> {
        take_into_quarantine(
            &d.join("rx").join("out"),
            transfer,
            name,
            ann,
            &d.join("quarantine").join("s-get"),
            NO_LIMIT,
        )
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

    fn quarantine_is_empty(d: &Path) -> bool {
        match fs::read_dir(d.join("quarantine").join("s-get")) {
            Ok(mut it) => it.next().is_none(),
            Err(_) => true,
        }
    }

    #[test]
    fn guest_names_and_announcements() {
        assert_eq!(guest_file_name(r"C:\Users\x\out.log").unwrap(), "out.log");
        assert_eq!(guest_file_name("C:/a/b.txt").unwrap(), "b.txt");
        assert_eq!(guest_file_name("plain.txt").unwrap(), "plain.txt");
        for bad in [
            r"C:\dir\",
            r"C:\dir\..",
            r"C:\x\NUL",
            r"C:\x\a:b",
            r"C:\x\~wsb-get.tmp",
        ] {
            assert!(guest_file_name(bad).is_err(), "{bad:?}");
        }
        assert_ne!(new_transfer_id(), new_transfer_id());
        assert!(validate_name(&new_transfer_id()).is_ok());

        let sha = to_hex(&crate::sha256::digest(b"x"));
        let a = parse_announce(&format!("ok 1 {sha}\r\n")).unwrap();
        assert_eq!(a.size, 1);
        assert_eq!(a.sha256, crate::sha256::digest(b"x"));
        assert_eq!(
            parse_announce(&format!("ok 1 {}", sha.to_uppercase())).unwrap(),
            a
        );
        for bad in [
            String::new(),
            format!("ko 1 {sha}"),
            format!("ok -1 {sha}"),
            format!("ok +1 {sha}"),
            format!("ok 1 {sha} extra"),
            format!("ok 1 {}", &sha[1..]),
            format!("ok 1 {}g", &sha[1..]),
            format!("ok  1 {sha}"),
            "ok 99999999999999999999999 x".into(),
        ] {
            assert!(parse_announce(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn valid_file_goes_to_quarantine_with_a_zone_mark() {
        let d = tmp("valid");
        let ann = publish(&d, "g-1", "report.txt", b"hello");
        // Something else the sandbox wrote in the same folder stays.
        fs::write(d.join("rx").join("out").join("g-1").join("other"), b"x").unwrap();
        let r = take(&d, "g-1", "report.txt", &ann).unwrap();
        assert_eq!(
            r.path,
            d.join("quarantine")
                .join("s-get")
                .join("g-1")
                .join("report.txt")
        );
        assert_eq!(fs::read(&r.path).unwrap(), b"hello");
        let mut ads = r.path.clone().into_os_string();
        ads.push(":Zone.Identifier");
        assert_eq!(fs::read(&ads).unwrap(), ZONE_IDENTIFIER);
        let src = d.join("rx").join("out").join("g-1");
        assert!(!src.join("report.txt").exists(), "source removed");
        assert!(src.join("other").exists(), "only the announced name");
        // Announced once, taken once.
        assert!(take(&d, "g-1", "report.txt", &ann).is_err());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn empty_transfer_folder_is_removed() {
        let d = tmp("emptydir");
        let ann = publish(&d, "g-2", "a.bin", b"");
        take(&d, "g-2", "a.bin", &ann).unwrap();
        assert!(!d.join("rx").join("out").join("g-2").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn alternate_streams_and_read_only_attribute_are_not_carried() {
        let d = tmp("ads");
        let ann = publish(&d, "g-1", "a.txt", b"data");
        let src = d.join("rx").join("out").join("g-1").join("a.txt");
        let mut ads = src.clone().into_os_string();
        ads.push(":Zone.Identifier");
        fs::write(&ads, b"[ZoneTransfer]\r\nZoneId=0\r\n").unwrap();
        let mut hidden = src.clone().into_os_string();
        hidden.push(":payload");
        fs::write(&hidden, b"hidden").unwrap();
        let mut perm = fs::metadata(&src).unwrap().permissions();
        perm.set_readonly(true);
        fs::set_permissions(&src, perm).unwrap();
        let r = take(&d, "g-1", "a.txt", &ann).unwrap();
        let mut zone = r.path.clone().into_os_string();
        zone.push(":Zone.Identifier");
        assert_eq!(fs::read(&zone).unwrap(), ZONE_IDENTIFIER, "zone forged");
        let mut payload = r.path.clone().into_os_string();
        payload.push(":payload");
        assert!(fs::read(&payload).is_err(), "stream carried over");
        assert!(!fs::metadata(&r.path).unwrap().permissions().readonly());
        assert!(!src.exists(), "read-only source still removed");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn mismatches_are_rejected_and_the_source_removed() {
        let d = tmp("mismatch");
        let data = b"some content".to_vec();
        for (i, what) in ["size", "hash", "content"].into_iter().enumerate() {
            let transfer = format!("g-{i}");
            let mut ann = publish(&d, &transfer, "f.bin", &data);
            let path = d.join("rx").join("out").join(&transfer).join("f.bin");
            match what {
                "size" => ann.size += 1,
                "hash" => ann.sha256[0] ^= 1,
                _ => fs::write(&path, b"some CONTENT").unwrap(),
            }
            assert!(
                take(&d, &transfer, "f.bin", &ann).is_err(),
                "{what} accepted"
            );
            assert!(!path.exists(), "{what}: source left");
            assert!(quarantine_is_empty(&d), "{what}: quarantine not empty");
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn oversized_announce_is_refused_before_opening() {
        let d = tmp("oversized");
        let ann = publish(&d, "g-1", "big.bin", &[7u8; 100]);
        let e = take_into_quarantine(
            &d.join("rx").join("out"),
            "g-1",
            "big.bin",
            &ann,
            &d.join("quarantine").join("s-get"),
            GetLimits {
                max_size: 99,
                min_free_space: 0,
            },
        )
        .unwrap_err();
        assert!(e.contains("--max-size"), "{e}");
        assert!(
            d.join("rx")
                .join("out")
                .join("g-1")
                .join("big.bin")
                .exists()
        );
        assert!(!d.join("quarantine").exists(), "nothing created");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn free_space_minimum_is_kept() {
        let d = tmp("free");
        let ann = publish(&d, "g-1", "f.bin", b"x");
        let e = take_into_quarantine(
            &d.join("rx").join("out"),
            "g-1",
            "f.bin",
            &ann,
            &d.join("quarantine").join("s-get"),
            GetLimits {
                max_size: 10,
                min_free_space: u64::MAX - 1,
            },
        )
        .unwrap_err();
        assert!(e.contains("free space"), "{e}");
        assert!(quarantine_is_empty(&d));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn bad_names_are_never_opened() {
        let d = tmp("names");
        let ann = publish(&d, "g-1", "victim.txt", b"x");
        for (transfer, name) in [
            ("g-1", r"..\g-1\victim.txt"),
            ("g-1", "CON"),
            ("g-1", "victim.txt:s"),
            (r"..\out\g-1", "victim.txt"),
            ("..", "victim.txt"),
        ] {
            assert!(take(&d, transfer, name, &ann).is_err(), "{transfer} {name}");
        }
        assert!(
            d.join("rx")
                .join("out")
                .join("g-1")
                .join("victim.txt")
                .exists()
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn junctions_are_never_followed() {
        let d = tmp("junctions");
        let outside = tmp("junctions-target");
        fs::create_dir(outside.join("g-1")).unwrap();
        fs::write(outside.join("g-1").join("f.txt"), b"keep").unwrap();
        let ann = Announced {
            size: 4,
            sha256: crate::sha256::digest(b"keep"),
        };
        // rx\out itself is a junction.
        let out = d.join("rx").join("out");
        fs::remove_dir(&out).unwrap();
        junction(&out, &outside);
        let e = take(&d, "g-1", "f.txt", &ann).unwrap_err();
        assert!(e.contains("not a plain directory"), "{e}");
        fs::remove_dir(&out).unwrap(); // the junction only
        fs::create_dir(&out).unwrap();
        // The transfer folder is a junction.
        junction(&out.join("g-1"), &outside.join("g-1"));
        let e = take(&d, "g-1", "f.txt", &ann).unwrap_err();
        assert!(e.contains("not a plain directory"), "{e}");
        // The announced name is a junction, or a folder.
        fs::create_dir(out.join("g-2")).unwrap();
        junction(&out.join("g-2").join("f.txt"), &outside.join("g-1"));
        assert!(take(&d, "g-2", "f.txt", &ann).is_err());
        fs::create_dir_all(out.join("g-3").join("f.txt")).unwrap();
        assert!(take(&d, "g-3", "f.txt", &ann).is_err());
        assert_eq!(
            fs::read(outside.join("g-1").join("f.txt")).unwrap(),
            b"keep"
        );
        assert!(quarantine_is_empty(&d));
        fs::remove_dir(out.join("g-1")).unwrap();
        fs::remove_dir(out.join("g-2").join("f.txt")).unwrap();
        let _ = fs::remove_dir_all(&d);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn hard_link_is_refused() {
        let d = tmp("hardlink");
        let other = d.join("elsewhere.txt");
        fs::write(&other, b"x").unwrap();
        fs::create_dir(d.join("rx").join("out").join("g-1")).unwrap();
        fs::hard_link(&other, d.join("rx").join("out").join("g-1").join("f.txt")).unwrap();
        let ann = Announced {
            size: 1,
            sha256: crate::sha256::digest(b"x"),
        };
        let e = take(&d, "g-1", "f.txt", &ann).unwrap_err();
        assert!(e.contains("hard links"), "{e}");
        assert!(other.exists(), "the other name stays");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn release_moves_without_replacing() {
        let d = tmp("release");
        let ann = publish(&d, "g-1", "r.txt", b"result");
        let r = take(&d, "g-1", "r.txt", &ann).unwrap();
        let dest_dir = d.join("dest");
        fs::create_dir(&dest_dir).unwrap();
        fs::write(dest_dir.join("r.txt"), b"mine").unwrap();
        let e = release(&r, &dest_dir).unwrap_err();
        assert!(e.contains("stays in"), "{e}");
        assert_eq!(fs::read(dest_dir.join("r.txt")).unwrap(), b"mine");
        assert!(r.path.exists());
        fs::remove_file(dest_dir.join("r.txt")).unwrap();
        let moved = release(&r, &dest_dir).unwrap();
        assert_eq!(moved, dest_dir.join("r.txt"));
        assert_eq!(fs::read(&moved).unwrap(), b"result");
        let mut zone = moved.into_os_string();
        zone.push(":Zone.Identifier");
        assert_eq!(fs::read(&zone).unwrap(), ZONE_IDENTIFIER);
        assert!(!r.path.exists());
        assert!(quarantine_is_empty(&d), "empty quarantine folder removed");
        assert!(release(&r, &d.join("missing")).is_err());
        let _ = fs::remove_dir_all(&d);
    }
}
