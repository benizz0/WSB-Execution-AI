//! Thin wrappers around the few Win32 APIs not exposed by the standard
//! library. Every `unsafe` block lives here.

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_INVALID_PARAMETER, FILETIME, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, LocalFree, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FindClose, FindFirstStreamW,
    FindNextStreamW, FindStreamInfoStandard, GetDiskFreeSpaceExW, GetFileInformationByHandle,
    ReadDirectoryChangesW, SYNCHRONIZE, WIN32_FIND_STREAM_DATA,
};
use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleCtrlHandler,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::IO::{
    CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED,
};
use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, FlushViewOfFile, MEMORY_MAPPED_VIEW_ADDRESS,
    MapViewOfFile, PAGE_READONLY, PAGE_READWRITE, UnmapViewOfFile,
};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, GetCurrentProcess, GetProcessTimes, OpenMutexW, OpenProcess,
    OpenProcessToken, OpenThread, PROCESS_SYNCHRONIZE, ReleaseMutex, ResumeThread,
    THREAD_SUSPEND_RESUME, WaitForSingleObject,
};

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

fn raw(file: &File) -> HANDLE {
    file.as_raw_handle() as HANDLE
}

// ---------------------------------------------------------------------------
// File identity
// ---------------------------------------------------------------------------

/// Stable identity of an open file (volume serial + file index).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
    pub volume_serial: u32,
    pub file_index: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct FileInfo {
    pub identity: FileIdentity,
    pub attributes: u32,
    pub links: u32,
    pub size: u64,
}

impl FileInfo {
    pub fn is_reparse_point(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
}

pub fn file_info(file: &File) -> io::Result<FileInfo> {
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(raw(file), &mut info) } == 0 {
        return Err(last_error());
    }
    Ok(FileInfo {
        identity: FileIdentity {
            volume_serial: info.dwVolumeSerialNumber,
            file_index: ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64,
        },
        attributes: info.dwFileAttributes,
        links: info.nNumberOfLinks,
        size: ((info.nFileSizeHigh as u64) << 32) | info.nFileSizeLow as u64,
    })
}

/// Bytes free on the volume holding `path`, as available to the calling
/// user (disk quotas included).
pub fn free_space(path: &Path) -> io::Result<u64> {
    let w = wide(path.as_os_str());
    let mut avail = 0u64;
    if unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, null_mut(), null_mut()) } == 0 {
        return Err(last_error());
    }
    Ok(avail)
}

/// Sizes of the data streams of a file or directory: the unnamed stream
/// and every alternate data stream (`name:stream`), which the plain file
/// size does not include. Returns `(total bytes, stream count)`; stops after
/// `max_streams` streams (the count then exceeds the bound). A failure in
/// the middle of the listing is returned as an error, never as a partial
/// count.
pub fn stream_sizes(path: &Path, max_streams: u32) -> io::Result<(u64, u32)> {
    let w = wide(path.as_os_str());
    let mut data: WIN32_FIND_STREAM_DATA = unsafe { std::mem::zeroed() };
    let h = unsafe {
        FindFirstStreamW(
            w.as_ptr(),
            FindStreamInfoStandard,
            (&mut data as *mut WIN32_FIND_STREAM_DATA).cast(),
            0,
        )
    };
    if h == INVALID_HANDLE_VALUE {
        let e = last_error();
        // No stream at all (a directory without alternate streams).
        if stream_listing_ended(&e) {
            return Ok((0, 0));
        }
        return Err(e);
    }
    let (mut total, mut count) = (0u64, 0u32);
    let end = loop {
        total = total.saturating_add(data.StreamSize.max(0) as u64);
        count += 1;
        if count > max_streams {
            break Ok(());
        }
        if unsafe { FindNextStreamW(h, (&mut data as *mut WIN32_FIND_STREAM_DATA).cast()) } == 0 {
            // Read the error before `FindClose`, which may overwrite it.
            let e = last_error();
            break if stream_listing_ended(&e) {
                Ok(())
            } else {
                Err(e)
            };
        }
    };
    unsafe {
        FindClose(h);
    }
    end?;
    Ok((total, count))
}

/// Whether a failed `FindFirstStreamW` / `FindNextStreamW` means the
/// listing is complete (`ERROR_HANDLE_EOF`). Any other error (I/O error,
/// access change) leaves streams unseen and must fail the measure.
fn stream_listing_ended(e: &io::Error) -> bool {
    const ERROR_HANDLE_EOF: i32 = 38;
    e.raw_os_error() == Some(ERROR_HANDLE_EOF)
}

/// Mark a file as sparse (unwritten ranges consume no disk space).
pub fn set_sparse(file: &File) -> io::Result<()> {
    let mut ret = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            raw(file),
            FSCTL_SET_SPARSE,
            null(),
            0,
            null_mut(),
            0,
            &mut ret,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(last_error());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Process metrics
// ---------------------------------------------------------------------------

fn filetime_to_duration(ft: FILETIME) -> Duration {
    let ticks = ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64;
    Duration::from_nanos(ticks.saturating_mul(100))
}

/// User + kernel CPU time consumed by the current process.
pub fn process_cpu_time() -> Duration {
    let mut c = FILETIME::default();
    let mut e = FILETIME::default();
    let mut k = FILETIME::default();
    let mut u = FILETIME::default();
    let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
    if ok == 0 {
        return Duration::ZERO;
    }
    filetime_to_duration(k) + filetime_to_duration(u)
}

#[derive(Debug, Clone, Copy, Default)]
pub struct MemoryUsage {
    pub working_set: u64,
    pub peak_working_set: u64,
    pub private_bytes: u64,
}

pub fn process_memory() -> MemoryUsage {
    let mut pmc: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) };
    if ok == 0 {
        return MemoryUsage::default();
    }
    MemoryUsage {
        working_set: pmc.WorkingSetSize as u64,
        peak_working_set: pmc.PeakWorkingSetSize as u64,
        private_bytes: pmc.PagefileUsage as u64,
    }
}

// ---------------------------------------------------------------------------
// Job objects
// ---------------------------------------------------------------------------

/// Job object configured with KILL_ON_JOB_CLOSE: closing the last handle
/// terminates every process still assigned to it.
pub struct Job(HANDLE);

// SAFETY: a job handle can be used from any thread.
unsafe impl Send for Job {}
unsafe impl Sync for Job {}

impl Job {
    pub fn new() -> io::Result<Self> {
        let h = unsafe { CreateJobObjectW(null(), null()) };
        if h.is_null() {
            return Err(last_error());
        }
        let job = Job(h);
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            return Err(last_error());
        }
        Ok(job)
    }

    pub fn assign(&self, process: &std::process::Child) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle as _;
        let ok = unsafe { AssignProcessToJobObject(self.0, process.as_raw_handle() as HANDLE) };
        if ok == 0 {
            return Err(last_error());
        }
        Ok(())
    }

    /// Terminate every process in the job (the whole process tree).
    pub fn terminate(&self, exit_code: u32) {
        unsafe {
            TerminateJobObject(self.0, exit_code);
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// Wait until the process exits or `timeout` elapses. Returns true if exited.
pub fn wait_for_process(child: &std::process::Child, timeout: Duration) -> bool {
    use std::os::windows::io::AsRawHandle as _;
    let ms = timeout.as_millis().min(u32::MAX as u128 - 1) as u32;
    unsafe { WaitForSingleObject(child.as_raw_handle() as HANDLE, ms) == WAIT_OBJECT_0 }
}

/// Wait until the process with this id is gone or `timeout` elapses.
/// Returns true only if it is known to be gone: no process has this id, or
/// the one that has it exited. A process that cannot be opened (access
/// denied) counts as still running, and so does a reused id: callers use
/// the answer to relax a safety check, so every doubt keeps it.
pub fn wait_pid_exit(pid: u32, timeout: Duration) -> bool {
    if pid == 0 {
        return false;
    }
    let h = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if h.is_null() {
        return unsafe { GetLastError() } == ERROR_INVALID_PARAMETER;
    }
    let ms = timeout.as_millis().min(u32::MAX as u128 - 1) as u32;
    let gone = unsafe { WaitForSingleObject(h, ms) } == WAIT_OBJECT_0;
    unsafe {
        CloseHandle(h);
    }
    gone
}

/// Resume every thread of a process created with CREATE_SUSPENDED.
/// Returns the number of threads resumed.
pub fn resume_process_threads(pid: u32) -> io::Result<usize> {
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snap == INVALID_HANDLE_VALUE {
        return Err(last_error());
    }
    let mut resumed = 0;
    let mut te: THREADENTRY32 = unsafe { std::mem::zeroed() };
    te.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
    let mut more = unsafe { Thread32First(snap, &mut te) } != 0;
    while more {
        if te.th32OwnerProcessID == pid {
            let th = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, te.th32ThreadID) };
            if !th.is_null() {
                unsafe {
                    ResumeThread(th);
                    CloseHandle(th);
                }
                resumed += 1;
            }
        }
        more = unsafe { Thread32Next(snap, &mut te) } != 0;
    }
    unsafe {
        CloseHandle(snap);
    }
    if resumed == 0 {
        return Err(io::Error::other("no thread found to resume"));
    }
    Ok(resumed)
}

// ---------------------------------------------------------------------------
// Console Ctrl-C
// ---------------------------------------------------------------------------

static CTRL_C: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn ctrl_handler(_ctrl_type: u32) -> windows_sys::core::BOOL {
    CTRL_C.store(true, Ordering::SeqCst);
    1
}

/// Replace the default Ctrl-C behaviour (process termination) by a flag.
pub fn install_ctrl_c_handler() {
    unsafe {
        SetConsoleCtrlHandler(Some(ctrl_handler), 1);
    }
}

pub fn ctrl_c_flag() -> &'static AtomicBool {
    &CTRL_C
}

// ---------------------------------------------------------------------------
// Single instance mutex
// ---------------------------------------------------------------------------

/// A named mutex owned by the current thread, released on drop. Not
/// `Send`: a mutex must be released by the thread that acquired it.
pub struct HeldMutex(HANDLE);

impl Drop for HeldMutex {
    fn drop(&mut self) {
        unsafe {
            ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

/// Acquire a named mutex shared between processes, waiting up to
/// `timeout`. Returns `None` on timeout. A mutex abandoned by a process that
/// died while holding it is acquired normally.
pub fn lock_mutex(name: &str, timeout: Duration) -> io::Result<Option<HeldMutex>> {
    let w = wide(OsStr::new(name));
    let h = unsafe { CreateMutexW(null(), 0, w.as_ptr()) };
    if h.is_null() {
        return Err(last_error());
    }
    let ms = timeout.as_millis().min(u32::MAX as u128 - 1) as u32;
    match unsafe { WaitForSingleObject(h, ms) } {
        WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Some(HeldMutex(h))),
        r => {
            let e = (r != WAIT_TIMEOUT).then(last_error);
            unsafe {
                CloseHandle(h);
            }
            e.map_or(Ok(None), Err)
        }
    }
}

pub struct NamedMutex(HANDLE);

unsafe impl Send for NamedMutex {}

impl Drop for NamedMutex {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// Make this process' standard handles non-inheritable.
///
/// `CreateProcess` is called with handle inheritance enabled by std, so a
/// long-lived detached child (the local agent) would otherwise inherit our
/// stdout/stderr pipes and keep them open: a caller reading our output
/// (`cmd | ...`, a test harness) would then never see EOF. Children spawned
/// with `Stdio::inherit()` are unaffected (std duplicates the handle).
/// Start this executable again as `<command> <args...>`, detached: no
/// console, own process group, no inherited standard handles. Returns the
/// process id.
pub fn spawn_detached_self(command: &str, args: &[String]) -> io::Result<u32> {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::{
        CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, DETACHED_PROCESS,
    };
    std::process::Command::new(std::env::current_exe()?)
        .arg(command)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
        .spawn()
        .map(|c| c.id())
}

pub fn disable_std_handle_inheritance() {
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        unsafe {
            let h = GetStdHandle(id);
            if !h.is_null() && h != INVALID_HANDLE_VALUE {
                SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

/// Does a named mutex exist (some process holds it)? Never creates it.
pub fn mutex_exists(name: &str) -> bool {
    let w = wide(OsStr::new(name));
    let h = unsafe { OpenMutexW(SYNCHRONIZE, 0, w.as_ptr()) };
    if h.is_null() {
        return false;
    }
    unsafe {
        CloseHandle(h);
    }
    true
}

/// Returns `None` if another process already owns a mutex with this name.
pub fn single_instance(name: &str) -> io::Result<Option<NamedMutex>> {
    let w = wide(OsStr::new(name));
    let h = unsafe { CreateMutexW(null(), 0, w.as_ptr()) };
    if h.is_null() {
        return Err(last_error());
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            CloseHandle(h);
        }
        return Ok(None);
    }
    Ok(Some(NamedMutex(h)))
}

// ---------------------------------------------------------------------------
// Private directory
// ---------------------------------------------------------------------------

/// String SID of the user owning the current process token.
pub fn current_user_sid() -> io::Result<String> {
    let mut token: HANDLE = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(last_error());
    }
    let mut buf = vec![0u64; 128]; // 1 KiB, 8-byte aligned
    let mut len = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr() as *mut _,
            (buf.len() * 8) as u32,
            &mut len,
        )
    };
    let err = last_error();
    unsafe {
        CloseHandle(token);
    }
    if ok == 0 {
        return Err(err);
    }
    let user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    let mut s: windows_sys::core::PWSTR = null_mut();
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut s) } == 0 {
        return Err(last_error());
    }
    let mut n = 0;
    while unsafe { *s.add(n) } != 0 {
        n += 1;
    }
    let out = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(s, n) });
    unsafe {
        LocalFree(s as _);
    }
    Ok(out)
}

/// Create a directory with a protected DACL granting full control to
/// SYSTEM, Administrators and the current user only. Children inherit it.
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    let sid = current_user_sid()?;
    if !sid.starts_with("S-1-")
        || !sid
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'-' || b == b'S')
    {
        return Err(io::Error::other("unexpected user SID format"));
    }
    // P = protected (no inheritance from parent), OICI = inherited by children.
    let sddl = wide(OsStr::new(&format!(
        "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{sid})"
    )));
    let mut sd: PSECURITY_DESCRIPTOR = null_mut();
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1, &mut sd, null_mut())
    };
    if ok == 0 {
        return Err(last_error());
    }
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd,
        bInheritHandle: 0,
    };
    let p = wide(path.as_os_str());
    let ok = unsafe { CreateDirectoryW(p.as_ptr(), &sa) };
    let err = last_error();
    unsafe {
        LocalFree(sd as _);
    }
    if ok == 0 {
        return Err(err);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Memory mapping (diagnostics only)
// ---------------------------------------------------------------------------

pub struct Mapping {
    map: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    len: usize,
}

impl Mapping {
    /// Map the first `len` bytes of `file`. The file must be at least `len` long.
    pub fn new(file: &File, len: usize, writable: bool) -> io::Result<Self> {
        let protect = if writable {
            PAGE_READWRITE
        } else {
            PAGE_READONLY
        };
        let map = unsafe { CreateFileMappingW(raw(file), null(), protect, 0, len as u32, null()) };
        if map.is_null() {
            return Err(last_error());
        }
        let access = if writable {
            FILE_MAP_READ | FILE_MAP_WRITE
        } else {
            FILE_MAP_READ
        };
        let view = unsafe { MapViewOfFile(map, access, 0, 0, len) };
        if view.Value.is_null() {
            let e = last_error();
            unsafe {
                CloseHandle(map);
            }
            return Err(e);
        }
        Ok(Self { map, view, len })
    }

    pub fn read_u64(&self, offset: usize) -> u64 {
        assert!(offset + 8 <= self.len);
        unsafe { std::ptr::read_volatile((self.view.Value as *const u8).add(offset) as *const u64) }
    }

    pub fn write_u64(&self, offset: usize, v: u64) {
        assert!(offset + 8 <= self.len);
        unsafe {
            std::ptr::write_volatile((self.view.Value as *mut u8).add(offset) as *mut u64, v);
        }
    }

    pub fn write_bytes(&self, offset: usize, data: &[u8]) {
        assert!(offset + data.len() <= self.len);
        unsafe {
            std::ptr::copy_nonoverlapping(
                data.as_ptr(),
                (self.view.Value as *mut u8).add(offset),
                data.len(),
            );
        }
    }

    pub fn flush(&self) -> io::Result<()> {
        if unsafe { FlushViewOfFile(self.view.Value, self.len) } == 0 {
            return Err(last_error());
        }
        Ok(())
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            UnmapViewOfFile(self.view);
            CloseHandle(self.map);
        }
    }
}

// ---------------------------------------------------------------------------
// Directory change notifications (diagnostics only)
// ---------------------------------------------------------------------------

pub struct DirWatch {
    dir: File,
    event: HANDLE,
    ov: Box<OVERLAPPED>,
    buf: Vec<u32>,
    armed: bool,
}

impl DirWatch {
    pub fn new(path: &Path) -> io::Result<Self> {
        let dir = OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED)
            .open(path)?;
        let event = unsafe { CreateEventW(null(), 1, 0, null()) };
        if event.is_null() {
            return Err(last_error());
        }
        let mut ov: Box<OVERLAPPED> = Box::new(unsafe { std::mem::zeroed() });
        ov.hEvent = event;
        Ok(Self {
            dir,
            event,
            ov,
            buf: vec![0u32; 16 * 1024],
            armed: false,
        })
    }

    /// Start an asynchronous ReadDirectoryChangesW request.
    pub fn arm(&mut self) -> io::Result<()> {
        let ok = unsafe {
            ReadDirectoryChangesW(
                raw(&self.dir),
                self.buf.as_mut_ptr() as *mut _,
                (self.buf.len() * 4) as u32,
                0,
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_LAST_WRITE,
                null_mut(),
                &mut *self.ov,
                None,
            )
        };
        if ok == 0 {
            return Err(last_error());
        }
        self.armed = true;
        Ok(())
    }

    /// Wait for the armed request. Returns `None` on timeout (request cancelled),
    /// otherwise the list of `(action, file name)` notifications.
    pub fn wait(&mut self, timeout: Duration) -> io::Result<Option<Vec<(u32, String)>>> {
        if !self.armed {
            return Err(io::Error::other("watch not armed"));
        }
        let w = unsafe { WaitForSingleObject(self.event, timeout.as_millis() as u32) };
        let mut n = 0u32;
        self.armed = false;
        if w != WAIT_OBJECT_0 {
            unsafe {
                CancelIoEx(raw(&self.dir), &*self.ov);
                GetOverlappedResult(raw(&self.dir), &*self.ov, &mut n, 1);
            }
            return Ok(None);
        }
        if unsafe { GetOverlappedResult(raw(&self.dir), &*self.ov, &mut n, 0) } == 0 {
            return Err(last_error());
        }
        let bytes: &[u8] =
            unsafe { std::slice::from_raw_parts(self.buf.as_ptr() as *const u8, n as usize) };
        let mut out = Vec::new();
        let mut off = 0usize;
        while off + 12 <= bytes.len() {
            let next = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
            let action = u32::from_le_bytes(bytes[off + 4..off + 8].try_into().unwrap());
            let name_len =
                u32::from_le_bytes(bytes[off + 8..off + 12].try_into().unwrap()) as usize;
            let start = off + 12;
            let end = (start + name_len).min(bytes.len());
            let name: Vec<u16> = bytes[start..end]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            out.push((action, String::from_utf16_lossy(&name)));
            if next == 0 {
                break;
            }
            off += next;
        }
        Ok(Some(out))
    }
}

impl Drop for DirWatch {
    fn drop(&mut self) {
        if self.armed {
            let mut n = 0u32;
            unsafe {
                CancelIoEx(raw(&self.dir), &*self.ov);
                GetOverlappedResult(raw(&self.dir), &*self.ov, &mut n, 1);
            }
        }
        unsafe {
            CloseHandle(self.event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_end_of_file_completes_a_stream_listing() {
        assert!(stream_listing_ended(&io::Error::from_raw_os_error(38)));
        // Access denied, sharing violation, invalid handle, I/O device
        // error, network name deleted: streams may remain unseen.
        for code in [5, 6, 32, 64, 1117] {
            assert!(!stream_listing_ended(&io::Error::from_raw_os_error(code)));
        }
        assert!(!stream_listing_ended(&io::Error::other("x")));
    }
}
