//! `check-staged`: guest end of `put`. The host copies a file into the
//! staging folder (mapped read-only, `C:\bridge\in\staging`), then runs
//! this command with the file's announced path, size and SHA-256. The file
//! is opened once, by that name only, and must match both.
//!
//! The name is never looked up before the host announces it: the guest
//! keeps a looked-up, not-found name as "not found" for about 5 s
//! (`docs/spikes/mapped-files.md`).

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
};

use wsb_core::host::staging::validate_name;
use wsb_core::sha256::{Sha256, to_hex};

use crate::win;

const READ_CHUNK: usize = 1024 * 1024;

/// Open the announced file without following a link.
fn open_announced(path: &Path) -> Result<File, String> {
    OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Check the staged file at `path`: a plain file (no link, no folder) of
/// exactly `size` bytes whose SHA-256 is `sha256_hex` (case ignored).
/// Returns the line printed on success: `ok <size> <sha256>`.
pub fn check(path: &Path, size: u64, sha256_hex: &str) -> Result<String, String> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("the path has no file name")?;
    validate_name(name)?;
    let expected = sha256_hex.to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("--sha256 must be 64 hexadecimal digits".into());
    }
    let mut f = open_announced(path)?;
    let info = win::file_info(&f).map_err(|e| format!("{}: {e}", path.display()))?;
    if info.is_reparse_point() || info.attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        return Err(format!("{}: not a plain file", path.display()));
    }
    if info.size != size {
        return Err(format!(
            "{}: {} bytes, {size} announced",
            path.display(),
            info.size
        ));
    }
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; READ_CHUNK];
    let mut total = 0u64;
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > size {
            return Err(format!("{}: longer than announced", path.display()));
        }
        hash.update(&buf[..n]);
    }
    if total != size {
        return Err(format!("{}: shorter than announced", path.display()));
    }
    let actual = to_hex(&hash.finish());
    if actual != expected {
        return Err(format!("{}: SHA-256 mismatch", path.display()));
    }
    Ok(format!("ok {size} {actual}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("wsba-staged-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn checks_size_hash_and_file_type() {
        let t = tmp("check");
        let f = t.join("in.bin");
        fs::write(&f, b"hello").unwrap();
        let sha = to_hex(&wsb_core::sha256::digest(b"hello"));
        assert_eq!(check(&f, 5, &sha).unwrap(), format!("ok 5 {sha}"));
        assert!(check(&f, 5, &sha.to_uppercase()).is_ok(), "case ignored");
        assert!(check(&f, 4, &sha).unwrap_err().contains("announced"));
        let other = to_hex(&wsb_core::sha256::digest(b"hellO"));
        assert!(check(&f, 5, &other).unwrap_err().contains("mismatch"));
        assert!(check(&f, 5, "abc").is_err(), "short hash");
        assert!(check(&t.join("missing"), 5, &sha).is_err());
        assert!(check(&t.join("CON"), 5, &sha).is_err(), "device name");
        // A folder, and a junction, under an announced name.
        let dir = t.join("dir");
        fs::create_dir(&dir).unwrap();
        assert!(check(&dir, 0, &sha).is_err());
        let link = t.join("link");
        let ok = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            .arg(&dir)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "mklink /J failed");
        assert!(check(&link, 0, &sha).is_err());
        fs::remove_dir(&link).unwrap();
        let _ = fs::remove_dir_all(&t);
    }
}
