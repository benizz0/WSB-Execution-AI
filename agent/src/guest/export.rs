//! `export-file`: guest end of `get`. The host runs this command with the
//! guest file to bring back, the transfer folder to create under
//! `C:\bridge\rx\out` and the name to publish there. The file is copied
//! under a temporary name, then renamed inside the transfer folder, and only
//! then announced (`ok <size> <sha256>` on stdout): the host never sees a
//! partial file under the published name (`docs/spikes/mapped-files.md`,
//! finding 7).
//!
//! The host checks everything again: this side only keeps an honest agent
//! from copying more than asked.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

use wsb_core::host::staging::validate_name;
use wsb_core::sha256::{Sha256, to_hex};

/// Temporary name of the copy inside its transfer folder. Starts with the
/// reserved prefix, so it can never be a published name.
pub const TEMP_NAME: &str = "~wsb-get.tmp";
const COPY_CHUNK: usize = 1024 * 1024;

/// Open the source for reading, denying writers while it is copied, and
/// check it is a regular file within the size limit.
fn open_source(source: &Path, max_size: u64) -> Result<(File, u64), String> {
    let f = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(source)
        .map_err(|e| {
            format!(
                "{}: {e} (the file must not be open for writing)",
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
            "{}: {} bytes, above the limit of {max_size} bytes",
            source.display(),
            md.len()
        ));
    }
    Ok((f, md.len()))
}

/// Copy `src` (`expected` bytes) to the new file `dest`, hashing what is
/// written.
fn copy_hashed(src: &mut File, dest: &Path, expected: u64) -> Result<[u8; 32], String> {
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
        let n = src.read(&mut buf).map_err(|e| format!("read: {e}"))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > expected {
            return Err("the file grew while it was copied".into());
        }
        hash.update(&buf[..n]);
        out.write_all(&buf[..n])
            .map_err(|e| format!("write {}: {e}", dest.display()))?;
    }
    if total != expected {
        return Err("the file shrank while it was copied".into());
    }
    out.sync_all()
        .map_err(|e| format!("flush {}: {e}", dest.display()))?;
    Ok(hash.finish())
}

/// Create the transfer folder `out`: its parent (`rx\out`) may already
/// exist, `out` itself must not.
fn create_transfer_dir(out: &Path) -> Result<(), String> {
    let parent = out
        .parent()
        .ok_or_else(|| format!("{}: no parent folder", out.display()))?;
    match fs::create_dir(parent) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("create {}: {e}", parent.display())),
    }
    fs::create_dir(out).map_err(|e| format!("create {}: {e}", out.display()))
}

/// Copy `source` to `out\name` (temporary name, then rename). Returns the
/// line printed on success: `ok <size> <sha256>`. On error, nothing this
/// command wrote is left in `out`.
pub fn export(source: &Path, out: &Path, name: &str, max_size: u64) -> Result<String, String> {
    validate_name(name)?;
    let (mut src, size) = open_source(source, max_size)?;
    create_transfer_dir(out)?;
    let tmp = out.join(TEMP_NAME);
    let dest = out.join(name);
    let done = copy_hashed(&mut src, &tmp, size).and_then(|sha| {
        fs::rename(&tmp, &dest).map_err(|e| format!("rename to {}: {e}", dest.display()))?;
        Ok(sha)
    });
    match done {
        Ok(sha) => Ok(format!("ok {size} {}", to_hex(&sha))),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            let _ = fs::remove_dir(out);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("wsba-export-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn copies_under_the_announced_name() {
        let t = tmp("ok");
        let src = t.join("report.txt");
        fs::write(&src, b"hello").unwrap();
        fs::create_dir(t.join("rx")).unwrap();
        let out = t.join("rx").join("out").join("g-1");
        let line = export(&src, &out, "report.txt", 5).unwrap();
        let sha = to_hex(&wsb_core::sha256::digest(b"hello"));
        assert_eq!(line, format!("ok 5 {sha}"));
        assert_eq!(fs::read(out.join("report.txt")).unwrap(), b"hello");
        assert!(!out.join(TEMP_NAME).exists());
        // The transfer folder is never reused.
        assert!(export(&src, &out, "report.txt", 5).is_err());
        let _ = fs::remove_dir_all(&t);
    }

    #[test]
    fn refuses_oversized_folders_and_bad_names() {
        let t = tmp("refused");
        let src = t.join("big.bin");
        fs::write(&src, vec![0u8; 10]).unwrap();
        let out = t.join("out").join("g-1");
        assert!(
            export(&src, &out, "big.bin", 9)
                .unwrap_err()
                .contains("limit")
        );
        assert!(!out.exists(), "nothing created for a refused file");
        assert!(export(&t, &out, "dir", 100).is_err(), "folder");
        assert!(export(&t.join("missing"), &out, "missing", 100).is_err());
        for bad in ["..", "a\\b", "CON", "~wsb-get.tmp", ""] {
            assert!(export(&src, &out, bad, 100).is_err(), "{bad:?}");
        }
        assert!(!out.exists());
        let _ = fs::remove_dir_all(&t);
    }
}
