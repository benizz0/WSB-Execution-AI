//! `put`: copy a host file into the staging folder of the session, mapped
//! read-only in the sandbox (`C:\bridge\in\staging`).
//!
//! Publishing follows the mapped-folder spike (`docs/spikes/mapped-files.md`):
//! - every transfer gets a new, uniquely named sub-folder: a name is never
//!   reused, so the guest never looked it up before (the guest keeps a
//!   looked-up, not-found name as "not found" for about 5 s);
//! - the file is written under a temporary name and renamed inside that
//!   sub-folder (renames into the root of a read-only mapping fail while
//!   the sandbox runs);
//! - only then is the name announced, and the guest opens it once and
//!   checks its size and SHA-256 (`wsb-agent check-staged`).
//!
//! The host source path always comes from the host caller, never from data
//! written by the sandbox.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

use crate::sha256::{DIGEST_LEN, Sha256};
use crate::win;

/// Default size limit of one staged file (`put --max-size`).
pub const DEFAULT_MAX_PUT_SIZE: u64 = 1024 * 1024 * 1024;
/// Longest accepted staged file name, in UTF-16 code units.
pub const MAX_NAME_LEN: usize = 128;
/// Prefix reserved for the temporary names of the toolkit.
pub const RESERVED_PREFIX: &str = "~wsb-";
/// Temporary name of a file being copied, inside its transfer folder.
const TEMP_NAME: &str = "~wsb-put.tmp";
const COPY_CHUNK: usize = 1024 * 1024;
/// How long a `put` waits for another `put` of the same session to finish
/// its copy.
const STAGING_LOCK_WAIT: Duration = Duration::from_secs(10 * 60);

/// Device names Windows reserves, with or without an extension.
const RESERVED_NAMES: [&str; 6] = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];

/// Check a staged file name: one plain path component that means the same
/// file on the host and in the sandbox.
///
/// Refused: empty or longer than [`MAX_NAME_LEN`]; path separators, drive
/// or stream colons, wildcards and the other characters Windows forbids in
/// names (`< > : " / \ | ? *`); control characters; `.` and `..`; a
/// leading space, a trailing space or dot (Windows strips them); device
/// names (`CON`, `NUL`, `COM1`, `LPT1`... with or without an extension);
/// names starting with [`RESERVED_PREFIX`].
pub fn validate_name(name: &str) -> Result<(), String> {
    let bad = |why: &str| Err(format!("invalid file name {name:?}: {why}"));
    if name.is_empty() {
        return bad("empty");
    }
    if name.encode_utf16().count() > MAX_NAME_LEN {
        return bad(&format!("longer than {MAX_NAME_LEN} characters"));
    }
    if let Some(c) = name
        .chars()
        .find(|c| c.is_control() || "<>:\"/\\|?*".contains(*c))
    {
        return bad(&format!("character {c:?} is not allowed"));
    }
    if name == "." || name == ".." {
        return bad("not a file name");
    }
    if name.starts_with(' ') || name.ends_with(' ') || name.ends_with('.') {
        return bad("leading or trailing space, or trailing dot");
    }
    // Device names apply to the part before the first dot, trailing spaces
    // ignored ("nul .txt" is NUL).
    let stem = name.split('.').next().unwrap_or("").trim_end_matches(' ');
    let upper = stem.to_uppercase();
    let numbered = ["COM", "LPT"].iter().any(|p| {
        upper.strip_prefix(p).is_some_and(|d| {
            let mut c = d.chars();
            matches!(
                (c.next(), c.next()),
                (Some('0'..='9' | '¹' | '²' | '³'), None)
            )
        })
    });
    if numbered || RESERVED_NAMES.contains(&upper.as_str()) {
        return bad("reserved device name");
    }
    if name
        .get(..RESERVED_PREFIX.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(RESERVED_PREFIX))
    {
        return bad(&format!("the prefix {RESERVED_PREFIX} is reserved"));
    }
    Ok(())
}

/// Default staged name: the file name of the host path.
pub fn default_name(source: &Path) -> Result<String, String> {
    source
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_owned)
        .ok_or_else(|| {
            format!(
                "{}: no usable file name, give one after the path",
                source.display()
            )
        })
}

/// A file published in the staging folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Staged {
    /// Transfer sub-folder, unique in the session.
    pub transfer: String,
    /// Validated file name.
    pub name: String,
    /// Full host path of the published file.
    pub host_path: PathBuf,
    pub size: u64,
    pub sha256: [u8; DIGEST_LEN],
}

impl Staged {
    /// Path of the file below `staging_root`, the staging folder as the
    /// reader sees it (`C:\bridge\in\staging` in the sandbox).
    pub fn path_under(&self, staging_root: &str) -> String {
        format!(
            r"{}\{}\{}",
            staging_root.trim_end_matches('\\'),
            self.transfer,
            self.name
        )
    }
}

/// Limits of one `put`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PutLimits {
    /// Largest accepted source file.
    pub max_size: u64,
    /// Free space that must remain on the volume of the staging folder
    /// once the file is copied (the disk guard's minimum).
    pub min_free_space: u64,
}

/// Open the source for reading, denying writers while it is copied, and
/// check it is a regular file within the size limit.
fn open_source(source: &Path, max_size: u64) -> Result<(File, u64), String> {
    let f = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(source)
        .map_err(|e| {
            format!(
                "{}: {e} (the source must not be open for writing)",
                source.display()
            )
        })?;
    let md = f
        .metadata()
        .map_err(|e| format!("{}: {e}", source.display()))?;
    if !md.is_file() {
        return Err(format!("{}: not a regular file", source.display()));
    }
    if md.len() > max_size {
        return Err(format!(
            "{}: {} bytes, above the limit of {max_size} bytes (--max-size)",
            source.display(),
            md.len()
        ));
    }
    Ok((f, md.len()))
}

/// Create a new transfer sub-folder of `staging`. `create_dir` fails if the
/// name exists, so a name is never reused within the session.
fn create_transfer_dir(staging: &Path) -> Result<(String, PathBuf), String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    for n in 0..100u32 {
        let id = format!(
            "p-{:x}-{:x}-{:08x}-{n}",
            now.as_secs(),
            std::process::id(),
            now.subsec_nanos()
        );
        let dir = staging.join(&id);
        match fs::create_dir(&dir) {
            Ok(()) => return Ok((id, dir)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("create {}: {e}", dir.display())),
        }
    }
    Err("no free transfer folder name".into())
}

/// Name of the cross-process mutex of one staging folder: FNV-1a of the
/// lower-case path, so the same folder always gets the same lock.
fn staging_mutex_name(staging: &Path) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in staging.to_string_lossy().to_lowercase().bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("Local\\wsb-toolkit-staging-{h:016x}")
}

/// Cross-process lock of one staging folder, held from the free-space
/// check to the end of the copy: two `put` of a session never spend the
/// same free space (the disk guard would stop the whole session). `None`
/// on timeout.
fn staging_lock(staging: &Path, wait: Duration) -> Result<Option<win::HeldMutex>, String> {
    win::lock_mutex(&staging_mutex_name(staging), wait)
        .map_err(|e| format!("cannot lock the staging folder: {e}"))
}

/// Copy `src` (`expected` bytes) to the new file `dest`, hashing what is
/// written. Fails if the source does not hold exactly `expected` bytes.
fn copy_hashed(src: &mut File, dest: &Path, expected: u64) -> Result<[u8; DIGEST_LEN], String> {
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(dest)
        .map_err(|e| format!("create {}: {e}", dest.display()))?;
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; COPY_CHUNK];
    let mut total = 0u64;
    loop {
        let n = src
            .read(&mut buf)
            .map_err(|e| format!("read source: {e}"))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > expected {
            return Err("the source grew while it was copied".into());
        }
        hash.update(&buf[..n]);
        out.write_all(&buf[..n])
            .map_err(|e| format!("write {}: {e}", dest.display()))?;
    }
    if total != expected {
        return Err("the source shrank while it was copied".into());
    }
    out.sync_all()
        .map_err(|e| format!("flush {}: {e}", dest.display()))?;
    Ok(hash.finish())
}

/// Copy `source` into a new transfer folder of `staging` as `name`.
///
/// `staging` must be a plain directory (not a link). The file is written
/// under a temporary name, then renamed inside its transfer folder. On
/// error, nothing is left in `staging`. Copies into the same `staging`
/// folder are serialized, free-space check included.
pub fn stage_file(
    staging: &Path,
    source: &Path,
    name: &str,
    limits: PutLimits,
) -> Result<Staged, String> {
    validate_name(name)?;
    let md = fs::symlink_metadata(staging).map_err(|e| {
        format!(
            "{}: {e} (session started by an older build? restart it)",
            staging.display()
        )
    })?;
    if !md.is_dir() || md.file_type().is_symlink() {
        return Err(format!("{}: not a plain folder", staging.display()));
    }
    let (mut src, size) = open_source(source, limits.max_size)?;
    let _lock = staging_lock(staging, STAGING_LOCK_WAIT)?
        .ok_or("another put of this session is still copying; try again later")?;
    let free = win::free_space(staging)
        .map_err(|e| format!("cannot read free space of {}: {e}", staging.display()))?;
    if free < size.saturating_add(limits.min_free_space) {
        return Err(format!(
            "not enough host free space: {free} bytes free, {size} needed plus the minimum of {} bytes (--min-free-space)",
            limits.min_free_space
        ));
    }
    let (transfer, dir) = create_transfer_dir(staging)?;
    let tmp = dir.join(TEMP_NAME);
    let host_path = dir.join(name);
    let published = copy_hashed(&mut src, &tmp, size).and_then(|sha256| {
        fs::rename(&tmp, &host_path)
            .map_err(|e| format!("rename to {}: {e}", host_path.display()))?;
        Ok(sha256)
    });
    match published {
        Ok(sha256) => Ok(Staged {
            transfer,
            name: name.to_string(),
            host_path,
            size,
            sha256,
        }),
        Err(e) => {
            discard(&dir);
            Err(e)
        }
    }
}

/// Remove a transfer folder and the files of this module in it. Only the
/// host writes in the staging folder: no link can appear there.
pub fn discard(transfer_dir: &Path) {
    if let Ok(entries) = fs::read_dir(transfer_dir) {
        for e in entries.flatten() {
            let _ = fs::remove_file(e.path());
        }
    }
    let _ = fs::remove_dir(transfer_dir);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("wsbb-staging-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("staging")).unwrap();
        d
    }

    const LIMITS: PutLimits = PutLimits {
        max_size: 1 << 20,
        min_free_space: 0,
    };

    #[test]
    fn names_are_validated() {
        for ok in [
            "setup.exe",
            "a",
            "data.tar.gz",
            ".hidden",
            "été 2026 (v2).txt",
            "console.log",
            "com10",
            "lpt",
            "nul_file",
            "~wsb",
            &"x".repeat(MAX_NAME_LEN),
        ] {
            assert!(validate_name(ok).is_ok(), "{ok:?} refused");
        }
        for bad in [
            "",
            ".",
            "..",
            r"a\b",
            "a/b",
            "c:x",
            "x:stream",
            "a*",
            "a?",
            "a|b",
            "a<b",
            "a>b",
            "a\"b",
            "a\tb",
            "a\nb",
            "a\u{7f}",
            " lead",
            "trail ",
            "trail.",
            "CON",
            "con.txt",
            "Nul .txt",
            "aux",
            "prn.log",
            "COM1",
            "com9.dat",
            "lpt0",
            "COM¹",
            "conin$",
            "CONOUT$.x",
            "~wsb-put.tmp",
            "~WSB-x",
            &"x".repeat(MAX_NAME_LEN + 1),
        ] {
            assert!(validate_name(bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn stages_under_a_new_folder_with_its_hash() {
        let t = tmp("ok");
        let src = t.join("input.bin");
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        fs::write(&src, &data).unwrap();
        let staging = t.join("staging");
        let a = stage_file(&staging, &src, "in.bin", LIMITS).unwrap();
        let b = stage_file(&staging, &src, "in.bin", LIMITS).unwrap();
        assert_ne!(a.transfer, b.transfer, "a transfer folder was reused");
        for s in [&a, &b] {
            assert_eq!(s.size, data.len() as u64);
            assert_eq!(s.sha256, crate::sha256::digest(&data));
            assert_eq!(fs::read(&s.host_path).unwrap(), data);
            // Only the published file, no temporary name left.
            let dir = staging.join(&s.transfer);
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        }
        assert_eq!(
            a.path_under(r"C:\bridge\in\staging\"),
            format!(r"C:\bridge\in\staging\{}\in.bin", a.transfer)
        );
        let _ = fs::remove_dir_all(&t);
    }

    #[test]
    fn empty_file_is_staged() {
        let t = tmp("empty");
        let src = t.join("empty");
        fs::write(&src, b"").unwrap();
        let s = stage_file(&t.join("staging"), &src, "empty", LIMITS).unwrap();
        assert_eq!(s.size, 0);
        assert_eq!(s.sha256, crate::sha256::digest(b""));
        let _ = fs::remove_dir_all(&t);
    }

    #[test]
    fn refusals_leave_nothing_behind() {
        let t = tmp("refused");
        let staging = t.join("staging");
        let src = t.join("big");
        fs::write(&src, vec![0u8; 2048]).unwrap();
        let small = PutLimits {
            max_size: 2047,
            min_free_space: 0,
        };
        let e = stage_file(&staging, &src, "big", small).unwrap_err();
        assert!(e.contains("--max-size"), "{e}");
        assert!(stage_file(&staging, &src, "a/b", LIMITS).is_err());
        assert!(
            stage_file(&staging, &t, "dir", LIMITS).is_err(),
            "directory"
        );
        assert!(stage_file(&staging, &t.join("missing"), "m", LIMITS).is_err());
        let full = PutLimits {
            max_size: u64::MAX,
            min_free_space: u64::MAX,
        };
        let e = stage_file(&staging, &src, "big", full).unwrap_err();
        assert!(e.contains("free space"), "{e}");
        // A source held open for writing is refused.
        let w = OpenOptions::new().append(true).open(&src).unwrap();
        assert!(stage_file(&staging, &src, "big", LIMITS).is_err());
        drop(w);
        assert_eq!(fs::read_dir(&staging).unwrap().count(), 0);
        // Missing staging folder (session of an older build).
        let e = stage_file(&t.join("nope"), &src, "big", LIMITS).unwrap_err();
        assert!(e.contains("older build"), "{e}");
        let _ = fs::remove_dir_all(&t);
    }

    #[test]
    fn staging_lock_is_exclusive_per_folder() {
        let t = tmp("lock");
        let staging = t.join("staging");
        let held = staging_lock(&staging, Duration::ZERO).unwrap().unwrap();
        let s2 = staging.clone();
        let other = std::thread::spawn(move || {
            staging_lock(&s2, Duration::from_millis(50))
                .unwrap()
                .is_some()
        });
        assert!(!other.join().unwrap(), "acquired while held");
        // Another session's staging folder has its own lock.
        assert!(
            staging_lock(&t.join("other"), Duration::ZERO)
                .unwrap()
                .is_some()
        );
        // A put waits while the lock is held, then copies.
        let src = t.join("src");
        fs::write(&src, b"x").unwrap();
        let (s3, src2) = (staging.clone(), src.clone());
        let put = std::thread::spawn(move || stage_file(&s3, &src2, "x", LIMITS));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!put.is_finished(), "copied while the lock was held");
        assert_eq!(fs::read_dir(&staging).unwrap().count(), 0);
        drop(held);
        assert_eq!(put.join().unwrap().unwrap().size, 1);
        assert_eq!(
            staging_mutex_name(Path::new(r"C:\H\S\Staging")),
            staging_mutex_name(Path::new(r"c:\h\s\staging"))
        );
        let _ = fs::remove_dir_all(&t);
    }

    #[test]
    fn default_name_is_the_file_name() {
        assert_eq!(
            default_name(Path::new(r"C:\x\setup.msi")).unwrap(),
            "setup.msi"
        );
        assert!(default_name(Path::new(r"C:\")).is_err());
    }
}
