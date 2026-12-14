//! Files the sandbox announces in the session `rx\` folder (screenshots,
//! `get` transfers). The sandbox controls everything in `rx\`, so these
//! helpers never follow a link and only ever touch the announced name:
//! - [`pin_plain_dir`] holds a folder that must be a plain directory, so it
//!   cannot be renamed or replaced by a junction while it is used;
//! - [`open_announced`] opens a file without following a reparse point,
//!   denying writers and deleters while it is open;
//! - [`delete_open_file`] deletes the file behind that handle, never by
//!   path.

use std::fs;
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{ERROR_SHARING_VIOLATION, GENERIC_READ};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FileDispositionInfo, FileDispositionInfoEx, SetFileInformationByHandle,
};

use crate::win;

/// Open `path` as a plain directory without following a final reparse
/// point, and keep it from being renamed, replaced or deleted while the
/// handle is open (no `FILE_SHARE_DELETE`).
pub fn pin_plain_dir(path: &Path) -> io::Result<fs::File> {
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
/// reparse point; others may only read it while it is open. Retried for
/// `timeout` while it is not visible yet or still held by the writer.
pub fn open_announced(path: &Path, timeout: Duration) -> io::Result<fs::File> {
    let until = Instant::now() + timeout;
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
pub fn delete_open_file(f: &fs::File) -> io::Result<()> {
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
