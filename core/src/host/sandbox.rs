//! Windows Sandbox management: session directories, `.wsb` configuration
//! and the `wsb.exe` command line (Windows 11 24H2+ / Windows Sandbox CLI).

use std::fs;
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES,
};

use crate::win;

/// Mount points inside the sandbox.
pub const GUEST_AGENT_DIR: &str = r"C:\bridge\agent";
pub const GUEST_TX_DIR: &str = r"C:\bridge\tx";
pub const GUEST_RX_DIR: &str = r"C:\bridge\rx";
pub const GUEST_AGENT_EXE: &str = r"C:\bridge\agent\wsb-agent.exe";
/// Parent of the extra read-only folders (`start --map-ro`).
pub const GUEST_INPUT_DIR: &str = r"C:\bridge\in";
/// Name of the session staging folder (`put`): `<session>\staging` on the
/// host, mapped read-only as [`GUEST_STAGING_DIR`]. Reserved among the
/// `--map-ro` mount points.
pub const STAGING_DIR: &str = "staging";
pub const GUEST_STAGING_DIR: &str = r"C:\bridge\in\staging";
/// Folder of `rx\` where the agent publishes the files of `get`, one
/// sub-folder per transfer: `<session>\rx\out` on the host,
/// [`GUEST_OUT_DIR`] in the sandbox.
pub const OUT_DIR: &str = "out";
pub const GUEST_OUT_DIR: &str = r"C:\bridge\rx\out";
pub const MAX_READ_ONLY_MAPS: usize = 16;
pub const STREAM_FILE: &str = "stream.bin";
pub const AGENT_LOG: &str = "agent.log";
/// Transport files and log of the desktop agent (`start --desktop`).
pub const DESKTOP_FILE: &str = "desktop.bin";
pub const DESKTOP_LOG: &str = "desktop.log";
pub const EXE_NAME: &str = crate::AGENT_EXE_NAME;

/// Root directory for bridge state: `%WSB_BRIDGE_HOME%` or
/// `%USERPROFILE%\.wsb-bridge`. Not under `%LOCALAPPDATA%`: `wsb.exe` is a
/// packaged app and fails to map folders located there (0x80070002).
pub fn home_dir() -> io::Result<PathBuf> {
    let home = match std::env::var_os("WSB_BRIDGE_HOME") {
        Some(h) => PathBuf::from(h),
        None => {
            let profile = std::env::var_os("USERPROFILE")
                .ok_or_else(|| io::Error::other("USERPROFILE is not set"))?;
            PathBuf::from(profile).join(".wsb-bridge")
        }
    };
    if !home.exists() {
        win::create_private_dir(&home)?;
    }
    let sessions = home.join("sessions");
    if !sessions.exists() {
        fs::create_dir(&sessions)?;
    }
    Ok(home)
}

/// Paths of one session directory.
#[derive(Debug, Clone)]
pub struct SessionLayout {
    pub root: PathBuf,
}

impl SessionLayout {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Create a new, uniquely named session directory under `home/sessions`.
    pub fn create(home: &Path, prefix: &str) -> io::Result<Self> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let name = format!(
            "{prefix}-{}-{}-{:08x}",
            now.as_secs(),
            std::process::id(),
            now.subsec_nanos()
        );
        let root = home.join("sessions").join(name);
        // create_dir (not create_dir_all): fails if it already exists.
        fs::create_dir(&root)?;
        let l = Self { root };
        fs::create_dir(l.agent_dir())?;
        fs::create_dir(l.tx_dir())?;
        fs::create_dir(l.rx_dir())?;
        // Must exist before the sandbox starts: it is mapped at start-up.
        fs::create_dir(l.staging_dir())?;
        Ok(l)
    }

    pub fn agent_dir(&self) -> PathBuf {
        self.root.join("agent")
    }
    pub fn tx_dir(&self) -> PathBuf {
        self.root.join("tx")
    }
    pub fn rx_dir(&self) -> PathBuf {
        self.root.join("rx")
    }
    /// Files copied by `put`, one sub-folder per transfer. Written by the
    /// host only, read-only in the sandbox.
    pub fn staging_dir(&self) -> PathBuf {
        self.root.join(STAGING_DIR)
    }
    /// Files published by the agent for `get` (in `rx\`, written by the
    /// sandbox).
    pub fn out_dir(&self) -> PathBuf {
        self.rx_dir().join(OUT_DIR)
    }
    pub fn tx_file(&self) -> PathBuf {
        self.tx_dir().join(STREAM_FILE)
    }
    pub fn rx_file(&self) -> PathBuf {
        self.rx_dir().join(STREAM_FILE)
    }
    pub fn agent_exe(&self) -> PathBuf {
        self.agent_dir().join(EXE_NAME)
    }
    pub fn wsb_file(&self) -> PathBuf {
        self.root.join("sandbox.wsb")
    }
    pub fn lock_file(&self) -> PathBuf {
        self.root.join("host.lock")
    }
    pub fn agent_log(&self) -> PathBuf {
        self.rx_dir().join(AGENT_LOG)
    }
    pub fn desktop_tx_file(&self) -> PathBuf {
        self.tx_dir().join(DESKTOP_FILE)
    }
    pub fn desktop_rx_file(&self) -> PathBuf {
        self.rx_dir().join(DESKTOP_FILE)
    }
    pub fn desktop_lock_file(&self) -> PathBuf {
        self.root.join("desktop.lock")
    }
    pub fn desktop_log(&self) -> PathBuf {
        self.rx_dir().join(DESKTOP_LOG)
    }

    /// Copy the agent executable (next to the running host executable) into
    /// the (read-only mounted) agent folder.
    pub fn install_agent(&self) -> io::Result<()> {
        fs::copy(host_agent_exe()?, self.agent_exe())?;
        Ok(())
    }
}

/// The agent executable shipped with the host: `wsb-agent.exe` in the
/// directory of the running executable. Never looked up through `PATH`.
pub fn host_agent_exe() -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = exe
        .parent()
        .ok_or_else(|| io::Error::other("the running executable has no parent directory"))?;
    let agent = dir.join(crate::AGENT_EXE_NAME);
    match fs::symlink_metadata(&agent) {
        Ok(m) if m.is_file() => Ok(agent),
        Ok(_) => Err(io::Error::other(format!(
            "{} is not a regular file",
            agent.display()
        ))),
        Err(e) => Err(io::Error::new(
            e.kind(),
            format!(
                "{} not found next to {} ({e}); build or copy both executables together",
                crate::AGENT_EXE_NAME,
                exe.display()
            ),
        )),
    }
}

/// Extra host folder exposed read-only to the sandbox (`start --map-ro`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadOnlyMap {
    /// Canonical local path on the host (`X:\...`).
    pub host: PathBuf,
    /// Mount point inside the sandbox, under [`GUEST_INPUT_DIR`].
    pub guest: String,
}

/// User-selectable sandbox settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxOptions {
    /// Enable networking in the sandbox (disabled by default).
    pub network: bool,
    pub read_only: Vec<ReadOnlyMap>,
}

/// `\\?\C:\x` -> `C:\x`. Only local drive paths below a drive root are
/// accepted (no UNC share, no device path, no drive root).
fn plain_local_path(p: &Path) -> Option<PathBuf> {
    let s = p.to_str()?;
    let s = s.strip_prefix(r"\\?\").unwrap_or(s);
    let b = s.as_bytes();
    (b.len() > 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\')
        .then(|| PathBuf::from(s.trim_end_matches('\\')))
}

fn lower(p: &Path) -> PathBuf {
    PathBuf::from(p.to_string_lossy().to_lowercase())
}

/// Name of the mount point: the folder name restricted to a safe character
/// set, made unique (case-insensitively) among the other mappings.
fn guest_leaf(host: &Path, used: &mut Vec<String>) -> String {
    let base: String = host
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._- ".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let base = base.trim_matches([' ', '.']).to_string();
    let base = if base.is_empty() {
        "folder".to_string()
    } else {
        base
    };
    let mut name = base.clone();
    let mut n = 2;
    while used.contains(&name.to_lowercase()) {
        name = format!("{base}-{n}");
        n += 1;
    }
    used.push(name.to_lowercase());
    name
}

/// Validate the folders requested with `--map-ro`. Each one must be an
/// existing local directory (links are resolved first), below a drive root,
/// and must neither contain nor be inside the bridge home directory (the
/// session files must stay out of reach of the sandbox).
pub fn resolve_read_only_maps(
    requested: &[PathBuf],
    home: &Path,
) -> Result<Vec<ReadOnlyMap>, String> {
    if requested.len() > MAX_READ_ONLY_MAPS {
        return Err(format!("at most {MAX_READ_ONLY_MAPS} --map-ro folders"));
    }
    let home = fs::canonicalize(home)
        .ok()
        .and_then(|h| plain_local_path(&h))
        .ok_or("cannot resolve the bridge home directory")?;
    let mut maps: Vec<ReadOnlyMap> = Vec::new();
    // `C:\bridge\in\staging` is the staging folder of the session.
    let mut used = vec![STAGING_DIR.to_string()];
    for r in requested {
        let canon = fs::canonicalize(r).map_err(|e| format!("--map-ro {}: {e}", r.display()))?;
        if !fs::metadata(&canon).map(|m| m.is_dir()).unwrap_or(false) {
            return Err(format!("--map-ro {}: not a directory", r.display()));
        }
        let host = plain_local_path(&canon).ok_or_else(|| {
            format!(
                "--map-ro {}: only local folders below a drive root (X:\\folder) can be mapped",
                r.display()
            )
        })?;
        let (h, hm) = (lower(&host), lower(&home));
        if h.starts_with(&hm) || hm.starts_with(&h) {
            return Err(format!(
                "--map-ro {}: overlaps the bridge home directory {}",
                host.display(),
                home.display()
            ));
        }
        if maps.iter().any(|m| lower(&m.host) == h) {
            return Err(format!("--map-ro {}: given twice", host.display()));
        }
        let guest = format!(r"{GUEST_INPUT_DIR}\{}", guest_leaf(&host, &mut used));
        maps.push(ReadOnlyMap { host, guest });
    }
    Ok(maps)
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Generate the sandbox configuration. `logon_command` is only used by the
/// manual mode (`WindowsSandbox.exe file.wsb`): with `wsb start`, no user
/// logs on and the agent is started with `wsb exec` instead.
pub fn sandbox_config_xml(
    layout: &SessionLayout,
    opts: &SandboxOptions,
    logon_command: Option<&str>,
) -> String {
    let folder = |host: PathBuf, guest: &str, ro: bool| {
        format!(
            "    <MappedFolder>\n      <HostFolder>{}</HostFolder>\n      <SandboxFolder>{}</SandboxFolder>\n      <ReadOnly>{}</ReadOnly>\n    </MappedFolder>\n",
            xml_escape(&host.to_string_lossy()),
            xml_escape(guest),
            ro
        )
    };
    let mut x = String::from("<Configuration>\n");
    x.push_str(if opts.network {
        "  <Networking>Default</Networking>\n"
    } else {
        "  <Networking>Disable</Networking>\n"
    });
    x.push_str("  <ClipboardRedirection>Disable</ClipboardRedirection>\n");
    x.push_str("  <PrinterRedirection>Disable</PrinterRedirection>\n");
    x.push_str("  <AudioInput>Disable</AudioInput>\n");
    x.push_str("  <VideoInput>Disable</VideoInput>\n");
    x.push_str("  <vGPU>Disable</vGPU>\n");
    x.push_str("  <MappedFolders>\n");
    x.push_str(&folder(layout.agent_dir(), GUEST_AGENT_DIR, true));
    x.push_str(&folder(layout.tx_dir(), GUEST_TX_DIR, true));
    x.push_str(&folder(layout.rx_dir(), GUEST_RX_DIR, false));
    x.push_str(&folder(layout.staging_dir(), GUEST_STAGING_DIR, true));
    for m in &opts.read_only {
        x.push_str(&folder(m.host.clone(), &m.guest, true));
    }
    x.push_str("  </MappedFolders>\n");
    if let Some(cmd) = logon_command {
        x.push_str(&format!(
            "  <LogonCommand>\n    <Command>{}</Command>\n  </LogonCommand>\n",
            xml_escape(cmd)
        ));
    }
    x.push_str("</Configuration>\n");
    x
}

// ---------------------------------------------------------------------------
// wsb.exe
// ---------------------------------------------------------------------------

fn wsb() -> Command {
    let mut c = Command::new("wsb.exe");
    c.stdin(Stdio::null());
    c
}

fn run_wsb(args: &[&str]) -> Result<String, String> {
    let out = wsb()
        .args(args)
        .output()
        .map_err(|e| format!("cannot run wsb.exe ({e}); is the Windows Sandbox CLI installed?"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "wsb {} failed ({}): {} {}",
            args.first().unwrap_or(&""),
            out.status,
            stdout.trim(),
            stderr.trim()
        ));
    }
    Ok(stdout)
}

pub fn wsb_available() -> bool {
    wsb()
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn is_guid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// Extract every `"Id": "<guid>"` value from wsb.exe `--raw` JSON output.
pub fn parse_ids(json: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut rest = json;
    while let Some(p) = rest.find("\"Id\"") {
        rest = &rest[p + 4..];
        let Some(q1) = rest.find('"') else { break };
        let after = &rest[q1 + 1..];
        let Some(q2) = after.find('"') else { break };
        let v = &after[..q2];
        if is_guid(v) {
            ids.push(v.to_ascii_lowercase());
        }
        rest = &after[q2 + 1..];
    }
    ids
}

pub fn wsb_start(config_xml: &str) -> Result<String, String> {
    let out = run_wsb(&["start", "--raw", "--config", config_xml])?;
    parse_ids(&out)
        .into_iter()
        .next()
        .ok_or_else(|| format!("unexpected wsb start output: {}", out.trim()))
}

pub fn wsb_list() -> Result<Vec<String>, String> {
    Ok(parse_ids(&run_wsb(&["list", "--raw"])?))
}

pub fn wsb_is_running(id: &str) -> Result<bool, String> {
    Ok(wsb_list()?.iter().any(|x| x.eq_ignore_ascii_case(id)))
}

/// Run a command as SYSTEM inside the sandbox (no user session exists when
/// the sandbox was started headless). Retries while the guest boots.
pub fn wsb_exec_system(id: &str, command: &str, retry_for: Duration) -> Result<(), String> {
    wsb_exec(id, "System", command, retry_for)
}

/// `wsb exec --run-as <run_as>` (`System` or `ExistingLogin`), retried until
/// `retry_for` has elapsed (the sandbox, or its user session, may not be
/// ready yet).
pub fn wsb_exec(id: &str, run_as: &str, command: &str, retry_for: Duration) -> Result<(), String> {
    wsb_exec_output(id, run_as, command, retry_for).map(|_| ())
}

/// What a successful `wsb exec` left to diagnose a launch: how many runs
/// it took (the earlier ones failed while the guest booted) and what the
/// last one printed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutput {
    pub attempts: u32,
    pub stdout: String,
}

impl std::fmt::Display for ExecOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "wsb exec succeeded after {} run(s)", self.attempts)?;
        match self.stdout.trim() {
            "" => write!(f, ", no output"),
            out => write!(
                f,
                ", output: {}",
                out.split_whitespace().collect::<Vec<_>>().join(" ")
            ),
        }
    }
}

impl ExecOutput {
    /// Exit code of the command run in the sandbox: the `ExitCode` field of
    /// the `--raw` JSON output (`wsb.exe` itself exits with 0 whatever it
    /// is).
    pub fn exit_code(&self) -> Option<i64> {
        let rest = &self.stdout[self.stdout.find("\"ExitCode\"")? + "\"ExitCode\"".len()..];
        let rest = rest.trim_start().strip_prefix(':')?.trim_start();
        let end = rest
            .char_indices()
            .find(|&(i, c)| !(c.is_ascii_digit() || (i == 0 && c == '-')))
            .map_or(rest.len(), |(i, _)| i);
        rest[..end].parse().ok()
    }
}

/// Exit code of a launch command whose probe file was not visible in the
/// guest (see [`spawn_command`]).
pub const PROBE_MISSING: i64 = 3;

/// Exit code of a launch command whose program did not create its
/// `wait_for` file in time (see [`spawn_command`]).
pub const WAIT_MISSING: i64 = 4;
/// Checks of the `wait_for` file of [`spawn_command`], about one second
/// apart.
const WAIT_ROUNDS: u32 = 10;

/// The `cmd.exe` line that starts `program args` detached.
///
/// With a `probe` path, it first checks that the file is visible in the
/// guest and, if not, exits with [`PROBE_MISSING`] once the program is
/// started: the program is started either way, the exit code only tells
/// what the guest saw.
///
/// With a `wait_for` path, the command does not end before that file
/// exists, for about [`WAIT_ROUNDS`] seconds at most, and exits with
/// [`WAIT_MISSING`] if it never came (the probe's code wins). A program
/// started by `wsb exec` can die while its DLLs initialise
/// (`STATUS_DLL_INIT_FAILED`) once the command that started it has ended
/// (#50): waiting for a file the program writes once running keeps that
/// command alive past that point. `ping` sleeps: the sandbox may have no
/// network, the loopback still answers. The `for` is in parentheses: in a
/// block, its body would take the rest of the line, exit included.
pub fn spawn_command(
    program: &str,
    args: &str,
    probe: Option<&str>,
    wait_for: Option<&str>,
) -> String {
    let start = format!("start \"\" /b \"{program}\" {args}");
    let (wait, ok) = match wait_for {
        None => (String::new(), String::new()),
        Some(w) => (
            format!(
                " & (for /l %i in (1,1,{WAIT_ROUNDS}) do (if not exist \"{w}\" ping -n 2 127.0.0.1 >nul))"
            ),
            format!(" & if exist \"{w}\" (exit 0) else (exit {WAIT_MISSING})"),
        ),
    };
    match probe {
        None => format!("cmd.exe /d /c {start}{wait}{ok}"),
        Some(p) => format!(
            "cmd.exe /d /c if exist \"{p}\" ({start}{wait}{ok}) else ({start}{wait} & exit {PROBE_MISSING})"
        ),
    }
}

/// [`wsb_exec`], keeping the output of the successful run.
pub fn wsb_exec_output(
    id: &str,
    run_as: &str,
    command: &str,
    retry_for: Duration,
) -> Result<ExecOutput, String> {
    let until = Instant::now() + retry_for;
    let mut attempts = 0;
    loop {
        attempts += 1;
        match run_wsb(&[
            "exec",
            "--raw",
            "--id",
            id,
            "--run-as",
            run_as,
            "--command",
            command,
        ]) {
            Ok(stdout) => return Ok(ExecOutput { attempts, stdout }),
            Err(_) if Instant::now() < until => std::thread::sleep(Duration::from_millis(500)),
            Err(e) => return Err(e),
        }
    }
}

/// Start `program args` detached inside the sandbox (`wsb exec` waits for
/// the process it starts, `start /b` returns immediately).
pub fn wsb_spawn_detached(id: &str, program: &str, args: &str) -> Result<(), String> {
    wsb_spawn_detached_output(id, program, args, None, None, SPAWN_RETRY_FOR).map(|_| ())
}

/// How long [`wsb_spawn_detached`] retries `wsb exec` while the guest boots.
pub const SPAWN_RETRY_FOR: Duration = Duration::from_secs(60);

/// [`wsb_spawn_detached`], keeping the output of `wsb exec`, with `wsb exec`
/// retried for `retry_for` (run once at least). With a `probe` path, the
/// exit code tells whether that file was visible in the guest at the launch;
/// with a `wait_for` path, `wsb exec` returns once the program created it
/// (see [`spawn_command`]).
pub fn wsb_spawn_detached_output(
    id: &str,
    program: &str,
    args: &str,
    probe: Option<&str>,
    wait_for: Option<&str>,
    retry_for: Duration,
) -> Result<ExecOutput, String> {
    wsb_exec_output(
        id,
        "System",
        &spawn_command(program, args, probe, wait_for),
        retry_for,
    )
}

/// `wsb connect --id <id>`: open the remote desktop client of the sandbox
/// (this creates the interactive user session on first use). Started
/// minimized through `cmd /c start /min`; not waited for.
pub fn wsb_connect(id: &str) -> Result<(), String> {
    if !is_guid(id) {
        return Err(format!("refusing to connect to invalid sandbox id {id:?}"));
    }
    // The client outlives this process: it must not inherit our output
    // pipes (a caller reading them would wait for it to exit).
    win::disable_std_handle_inheritance();
    Command::new("cmd.exe")
        .args([
            "/d", "/c", "start", "", "/min", "wsb.exe", "connect", "--id", id,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("cannot run wsb connect: {e}"))
        .and_then(|s| {
            if s.success() {
                Ok(())
            } else {
                Err(format!("wsb connect could not be started ({s})"))
            }
        })
}

/// Stop the sandbox with this exact id (never any other instance) and wait
/// until it is no longer listed.
pub fn wsb_stop(id: &str, wait: Duration) -> Result<(), String> {
    if !is_guid(id) {
        return Err(format!("refusing to stop invalid sandbox id {id:?}"));
    }
    if wsb_is_running(id)? {
        run_wsb(&["stop", "--id", id])?;
    }
    let until = Instant::now() + wait;
    while wsb_is_running(id)? {
        if Instant::now() >= until {
            return Err(format!("sandbox {id} still running after stop"));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(())
}

/// Manual mode: open the generated `.wsb` with WindowsSandbox.exe.
pub fn launch_wsb_file(path: &Path) -> io::Result<()> {
    let system = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let exe = PathBuf::from(system)
        .join("System32")
        .join("WindowsSandbox.exe");
    Command::new(exe)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Cleanup
// ---------------------------------------------------------------------------

/// Bounds of the cleanup of a session folder: the bounds of the disk
/// guard's scan, so a tree the guard accepted can always be removed.
pub const MAX_CLEANUP_ENTRIES: u64 = super::guard::MAX_SCAN_ENTRIES;
pub const MAX_CLEANUP_DEPTH: usize = super::guard::MAX_SCAN_DEPTH;
/// Folder of the bridge home that receives the `rx\` trees a cleanup could
/// not remove.
pub const QUARANTINE_DIR: &str = "quarantine";

/// Can anything still write into the session's `rx\` folder?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RxWriter {
    /// Confirmed stopped: `wsb.exe` no longer lists the sandbox, or the
    /// local agent process has exited. Nothing changes the tree while it
    /// is removed, so `rx\` is removed with its sub-folders, within bounds.
    Stopped,
    /// Possibly still running (manual mode, sandbox id unknown, local agent
    /// still alive): only the top-level files and links of `rx\` are
    /// removed, no sub-folder is entered.
    MaybeRunning,
}

fn is_reparse(md: &fs::Metadata) -> bool {
    md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn is_dir_attr(md: &fs::Metadata) -> bool {
    md.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0
}

/// A real directory, not a link or junction to one.
fn is_plain_dir(md: &fs::Metadata) -> bool {
    is_dir_attr(md) && !is_reparse(md)
}

/// Open a directory without following a final reparse point and keep it
/// from being renamed, replaced or deleted while the handle is open (no
/// `FILE_SHARE_DELETE`). Fails unless it is a plain directory.
fn pin_dir(path: &Path) -> io::Result<fs::File> {
    let f = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    if !is_plain_dir(&f.metadata()?) {
        return Err(io::Error::other("not a plain directory"));
    }
    Ok(f)
}

/// Clear the read-only attribute of `path` itself (on a link: of the link,
/// never of its target). Returns false if it was not set.
fn clear_readonly(path: &Path) -> io::Result<bool> {
    let f = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let mut perm = f.metadata()?.permissions();
    if !perm.readonly() {
        return Ok(false);
    }
    // Windows: clears FILE_ATTRIBUTE_READONLY only; the ACL is unchanged
    // (the lint is about Unix permission bits).
    #[allow(clippy::permissions_set_readonly_false)]
    perm.set_readonly(false);
    f.set_permissions(perm)?;
    Ok(true)
}

/// Remove one directory entry itself: a link or junction is removed as a
/// link (its target is never touched), a directory must already be empty.
/// A read-only attribute, which the sandbox can set, is cleared first.
fn remove_entry(path: &Path, md: &fs::Metadata) -> io::Result<()> {
    let rm = || {
        if is_dir_attr(md) {
            fs::remove_dir(path)
        } else {
            fs::remove_file(path)
        }
    };
    match rm() {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            if clear_readonly(path)? {
                rm()
            } else {
                Err(e)
            }
        }
        r => r,
    }
}

/// What a cleaning pass left behind.
#[derive(Debug, Default)]
struct Left {
    /// Could not be removed (still in use, access denied): a later pass may
    /// succeed.
    failed: Vec<PathBuf>,
    /// Deliberately left in place (a folder deeper than allowed, a tree
    /// over the entry bound): another pass cannot help.
    refused: Vec<PathBuf>,
}

impl Left {
    fn is_empty(&self) -> bool {
        self.failed.is_empty() && self.refused.is_empty()
    }
    fn len(&self) -> usize {
        self.failed.len() + self.refused.len()
    }
    fn paths(&self) -> impl Iterator<Item = String> + '_ {
        self.failed
            .iter()
            .chain(&self.refused)
            .map(|p| p.display().to_string())
    }
}

/// Bounded, link-safe removal of a tree written by the sandbox.
struct TreeCleaner {
    /// Entries that may still be visited.
    budget: u64,
    /// Deepest folder level entered (0: the root only).
    max_depth: usize,
    left: Left,
}

impl TreeCleaner {
    /// Remove `path`, `depth` levels below the root of the cleanup. A link
    /// is removed as a link. A folder is entered only once pinned and
    /// checked as a plain directory through the pinning handle, and only
    /// names listed in it are joined to its path: the walk never leaves the
    /// root and never goes through a link, even if the tree changes meanwhile.
    fn remove(&mut self, path: &Path, depth: usize) {
        let md = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(_) => return self.left.failed.push(path.to_path_buf()),
        };
        if is_plain_dir(&md) {
            if depth > self.max_depth {
                return self.left.refused.push(path.to_path_buf());
            }
            let before = self.left.len();
            match pin_dir(path) {
                Ok(_pin) => self.empty(path, depth),
                Err(e) if e.kind() == io::ErrorKind::NotFound => return,
                Err(_) => return self.left.failed.push(path.to_path_buf()),
            }
            if self.left.len() > before {
                return; // something inside stays, so does the folder
            }
        }
        match remove_entry(path, &md) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => self.left.failed.push(path.to_path_buf()),
        }
    }

    /// Remove the content of `dir`, pinned by the caller.
    fn empty(&mut self, dir: &Path, depth: usize) {
        let entries = match fs::read_dir(dir) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(_) => return self.left.failed.push(dir.to_path_buf()),
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return self.left.failed.push(dir.to_path_buf());
            };
            if self.budget == 0 {
                return self.left.refused.push(dir.to_path_buf());
            }
            self.budget -= 1;
            self.remove(&entry.path(), depth + 1);
        }
    }
}

/// Remove `dir` and its content, entering at most `max_depth` levels of
/// sub-folders (0: top-level files and links only) and visiting at most
/// `max_entries` entries. Returns what is left.
fn remove_tree(dir: &Path, max_entries: u64, max_depth: usize) -> Left {
    let mut c = TreeCleaner {
        budget: max_entries,
        max_depth,
        left: Left::default(),
    };
    c.remove(dir, 0);
    c.left
}

/// Move the leftover `rx\` tree of a session to
/// `<home>\quarantine\<session>-rx`. A rename within the bridge home (one
/// volume): nothing inside is opened, followed or copied.
fn quarantine_rx(layout: &SessionLayout, home: &Path) -> io::Result<PathBuf> {
    let q = home.join(QUARANTINE_DIR);
    match fs::create_dir(&q) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    if !is_plain_dir(&fs::symlink_metadata(&q)?) {
        return Err(io::Error::other(format!(
            "{} is not a plain folder",
            q.display()
        )));
    }
    let name = layout
        .root
        .file_name()
        .ok_or_else(|| io::Error::other("the session folder has no name"))?
        .to_string_lossy()
        .into_owned();
    let dest = (1..=100)
        .map(|n| match n {
            1 => q.join(format!("{name}-rx")),
            n => q.join(format!("{name}-rx-{n}")),
        })
        .find(|p| matches!(fs::symlink_metadata(p), Err(e) if e.kind() == io::ErrorKind::NotFound))
        .ok_or_else(|| io::Error::other("no free quarantine name"))?;
    fs::rename(layout.rx_dir(), &dest)?;
    Ok(dest)
}

/// Delete a session directory. Retries for a while because the sandbox may
/// still hold handles right after being stopped.
///
/// `agent\` and `tx\` (read-only in the sandbox) only hold files.
/// `staging\` (read-only in the sandbox, written by the host only) holds
/// one level of sub-folders, one per `put`. `rx\` is
/// written by the sandbox: see [`RxWriter`] for how deep it is removed.
/// What cannot be removed from `rx\` (a sub-folder while the sandbox may
/// still write, a tree over the bounds, or anything still failing at the
/// deadline) is moved to the quarantine folder of `home` and the session
/// is cleaned up anyway: returns the quarantine path then.
pub fn cleanup_session(
    layout: &SessionLayout,
    home: &Path,
    writer: RxWriter,
    retry_for: Duration,
) -> Result<Option<PathBuf>, String> {
    let until = Instant::now() + retry_for;
    let rx_depth = match writer {
        RxWriter::Stopped => MAX_CLEANUP_DEPTH,
        RxWriter::MaybeRunning => 0,
    };
    let mut quarantined = None;
    loop {
        let mut left: Vec<String> = Vec::new();
        for d in [layout.agent_dir(), layout.tx_dir()] {
            left.extend(remove_tree(&d, MAX_CLEANUP_ENTRIES, 0).paths());
        }
        // Absent in sessions created by older builds: nothing to remove.
        left.extend(remove_tree(&layout.staging_dir(), MAX_CLEANUP_ENTRIES, 1).paths());
        let rx = remove_tree(&layout.rx_dir(), MAX_CLEANUP_ENTRIES, rx_depth);
        if !rx.is_empty() {
            if !rx.refused.is_empty() || Instant::now() >= until {
                match quarantine_rx(layout, home) {
                    Ok(q) => quarantined = Some(q),
                    Err(e) => {
                        left.extend(rx.paths());
                        left.push(format!("(quarantine of rx failed: {e})"));
                    }
                }
            } else {
                left.extend(rx.paths());
            }
        }
        for f in [
            layout.wsb_file(),
            layout.lock_file(),
            layout.desktop_lock_file(),
        ] {
            if f.exists() && fs::remove_file(&f).is_err() {
                left.push(f.display().to_string());
            }
        }
        if left.is_empty() {
            return match fs::remove_dir(&layout.root) {
                Ok(()) => Ok(quarantined),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(quarantined),
                Err(e) => Err(format!("cannot remove {}: {e}", layout.root.display())),
            };
        }
        if Instant::now() >= until {
            return Err(format!("could not remove: {}", left.join(", ")));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("wsbb-unit-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn read_only_maps_are_validated() {
        let t = tmp("maps");
        let home = t.join("home");
        let a = t.join("a").join("Setup Files");
        let b = t.join("b").join("setup files");
        let odd = t.join("c").join("x&y#z");
        let staging = t.join("d").join("Staging");
        for d in [&home, &a, &b, &odd, &staging] {
            fs::create_dir_all(d).unwrap();
        }
        fs::create_dir_all(home.join("sessions")).unwrap();
        fs::write(t.join("file.txt"), b"x").unwrap();

        let m = resolve_read_only_maps(&[a.clone(), b.clone(), odd.clone()], &home).unwrap();
        assert_eq!(m[0].guest, r"C:\bridge\in\Setup Files");
        assert_eq!(m[1].guest, r"C:\bridge\in\setup files-2");
        assert_eq!(m[2].guest, r"C:\bridge\in\x_y_z");
        assert!(!m[0].host.to_string_lossy().starts_with(r"\\?\"));
        // The staging mount point of the session is reserved.
        let m = resolve_read_only_maps(&[staging], &home).unwrap();
        assert_eq!(m[0].guest, r"C:\bridge\in\Staging-2");

        let bad = |p: PathBuf| resolve_read_only_maps(&[p], &home).is_err();
        assert!(bad(home.clone()), "home itself");
        assert!(bad(home.join("sessions")), "inside home");
        assert!(bad(t.clone()), "parent of home");
        assert!(bad(t.join("missing")), "nonexistent");
        assert!(bad(t.join("file.txt")), "file");
        assert!(bad(PathBuf::from(r"C:\")), "drive root");
        assert!(
            resolve_read_only_maps(&[a.clone(), a.join(".")], &home).is_err(),
            "twice"
        );
        assert!(
            resolve_read_only_maps(&vec![a.clone(); 17], &home).is_err(),
            "too many"
        );
        let _ = fs::remove_dir_all(&t);
    }

    #[test]
    fn config_reflects_options() {
        let layout = SessionLayout::new(PathBuf::from(r"C:\h\s"));
        let x = sandbox_config_xml(&layout, &SandboxOptions::default(), None);
        assert!(x.contains("<Networking>Disable</Networking>"));
        assert_eq!(x.matches("<MappedFolder>").count(), 4);
        assert!(x.contains(
            "<HostFolder>C:\\h\\s\\staging</HostFolder>\n      <SandboxFolder>C:\\bridge\\in\\staging</SandboxFolder>\n      <ReadOnly>true</ReadOnly>"
        ));

        let o = SandboxOptions {
            network: true,
            read_only: vec![ReadOnlyMap {
                host: PathBuf::from(r"D:\in & out"),
                guest: r"C:\bridge\in\in _ out".into(),
            }],
        };
        let x = sandbox_config_xml(&layout, &o, None);
        assert!(x.contains("<Networking>Default</Networking>"));
        assert!(x.contains(
            "<HostFolder>D:\\in &amp; out</HostFolder>\n      <SandboxFolder>C:\\bridge\\in\\in _ out</SandboxFolder>\n      <ReadOnly>true</ReadOnly>"
        ));
        // The bridge folders keep their access mode.
        assert!(x.contains(
            "<SandboxFolder>C:\\bridge\\rx</SandboxFolder>\n      <ReadOnly>false</ReadOnly>"
        ));
        assert_eq!(x.matches("<ReadOnly>false</ReadOnly>").count(), 1);
    }

    #[test]
    fn parses_wsb_ids() {
        let j = r#"{ "WindowsSandboxEnvironments": [ { "Id": "265F7A05-876b-4822-a067-34bc18e020ac" }, { "Id": "bad" } ] }"#;
        assert_eq!(parse_ids(j), vec!["265f7a05-876b-4822-a067-34bc18e020ac"]);
        assert!(parse_ids("{}").is_empty());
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

    /// A session folder under `home/sessions`, with a host folder outside
    /// it that junctions in rx point to.
    fn session_with_junctions(name: &str) -> (PathBuf, SessionLayout, PathBuf) {
        let t = tmp(name);
        let home = t.join("home");
        fs::create_dir_all(home.join("sessions")).unwrap();
        let layout = SessionLayout::create(&home, "t").unwrap();
        let outside = t.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"host").unwrap();
        let rx = layout.rx_dir();
        fs::write(rx.join("stream.bin"), b"x").unwrap();
        fs::create_dir_all(rx.join("a").join("b")).unwrap();
        fs::write(rx.join("a").join("b").join("f"), b"y").unwrap();
        junction(&rx.join("link"), &outside);
        junction(&rx.join("a").join("link"), &outside);
        // A `put` transfer: one sub-folder of the staging folder.
        let transfer = layout.staging_dir().join("p-1");
        fs::create_dir(&transfer).unwrap();
        fs::write(transfer.join("in.txt"), b"in").unwrap();
        (home, layout, outside)
    }

    #[test]
    fn stopped_writer_removes_rx_tree_without_following_links() {
        let (home, layout, outside) = session_with_junctions("tree");
        let ro = layout.rx_dir().join("a").join("ro");
        fs::write(&ro, b"z").unwrap();
        let mut p = fs::metadata(&ro).unwrap().permissions();
        p.set_readonly(true);
        fs::set_permissions(&ro, p).unwrap();
        let q = cleanup_session(&layout, &home, RxWriter::Stopped, Duration::ZERO).unwrap();
        assert_eq!(q, None);
        assert!(!layout.root.exists());
        assert!(outside.join("keep.txt").is_file());
        assert!(!home.join(QUARANTINE_DIR).exists());
        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    #[test]
    fn running_writer_quarantines_sub_folders() {
        let (home, layout, outside) = session_with_junctions("quarantine");
        let q = cleanup_session(&layout, &home, RxWriter::MaybeRunning, Duration::ZERO)
            .unwrap()
            .expect("rx should be quarantined");
        assert!(!layout.root.exists(), "session folder left");
        assert!(q.starts_with(home.join(QUARANTINE_DIR)), "{}", q.display());
        // Top-level files and links went, the sub-folder was moved untouched.
        assert!(q.join("a").join("b").join("f").is_file());
        assert!(!q.join("stream.bin").exists());
        assert!(fs::symlink_metadata(q.join("link")).is_err());
        assert!(outside.join("keep.txt").is_file());
        let _ = fs::remove_dir_all(home.parent().unwrap());
    }

    #[test]
    fn tree_removal_is_bounded() {
        let t = tmp("bounds");
        let deep = t.join("deep");
        let mut d = deep.clone();
        for i in 0..5 {
            d = d.join(format!("d{i}"));
        }
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("f"), b"x").unwrap();
        // Depth: 5 levels of folders under the root, 4 allowed.
        let left = remove_tree(&deep, 100, 4);
        assert_eq!(left.refused.len(), 1, "{left:?}");
        assert!(left.failed.is_empty(), "{left:?}");
        assert!(d.join("f").is_file());
        assert!(remove_tree(&deep, 100, 5).is_empty());
        assert!(!deep.exists());

        let wide = t.join("wide");
        fs::create_dir(&wide).unwrap();
        for i in 0..10 {
            fs::write(wide.join(format!("f{i}")), b"x").unwrap();
        }
        let left = remove_tree(&wide, 4, 1);
        assert_eq!(left.refused, vec![wide.clone()], "{left:?}");
        assert_eq!(fs::read_dir(&wide).unwrap().count(), 6);
        assert!(remove_tree(&wide, 6, 1).is_empty());
        assert!(!wide.exists());
        let _ = fs::remove_dir_all(&t);
    }

    #[test]
    fn link_in_place_of_the_root_is_removed_as_a_link() {
        let t = tmp("rootlink");
        let target = t.join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep.txt"), b"host").unwrap();
        let link = t.join("rx");
        junction(&link, &target);
        assert!(remove_tree(&link, 100, 8).is_empty());
        assert!(fs::symlink_metadata(&link).is_err());
        assert!(target.join("keep.txt").is_file());
        let _ = fs::remove_dir_all(&t);
    }

    #[test]
    fn exec_output_is_reported() {
        let quiet = ExecOutput {
            attempts: 1,
            stdout: " \r\n".into(),
        };
        assert_eq!(
            quiet.to_string(),
            "wsb exec succeeded after 1 run(s), no output"
        );
        let said = ExecOutput {
            attempts: 3,
            stdout: "{\r\n  \"ExitCode\": 0\r\n}\r\n".into(),
        };
        assert_eq!(
            said.to_string(),
            "wsb exec succeeded after 3 run(s), output: { \"ExitCode\": 0 }"
        );
        assert_eq!(said.exit_code(), Some(0));
        assert_eq!(quiet.exit_code(), None);
        let code = |s: &str| {
            ExecOutput {
                attempts: 1,
                stdout: s.into(),
            }
            .exit_code()
        };
        assert_eq!(code("{\"ExitCode\" : 3}"), Some(PROBE_MISSING));
        assert_eq!(code("{\"ExitCode\": -1073741510}"), Some(-1073741510));
        assert_eq!(code("{\"ExitCode\": \"x\"}"), None);
        assert_eq!(code("{\"ExitCode\"}"), None);
    }

    #[test]
    fn spawn_command_probes_without_skipping_the_launch() {
        assert_eq!(
            spawn_command(r"C:\a\p.exe", "x --y", None, None),
            r#"cmd.exe /d /c start "" /b "C:\a\p.exe" x --y"#
        );
        // The form checked against wsb.exe: ExitCode 3 when the file is
        // missing, 0 when it is there, the program started in both cases.
        assert_eq!(
            spawn_command(r"C:\a\p.exe", "x", Some(r"C:\b\s.bin"), None),
            r#"cmd.exe /d /c if exist "C:\b\s.bin" (start "" /b "C:\a\p.exe" x) else (start "" /b "C:\a\p.exe" x & exit 3)"#
        );
        // Checked against wsb.exe as well: 0 once the log exists, 4 after
        // about 10 s without it, 3 when the probe file is missing.
        let wait =
            r#" & (for /l %i in (1,1,10) do (if not exist "C:\r\a.log" ping -n 2 127.0.0.1 >nul))"#;
        assert_eq!(
            spawn_command(r"C:\a\p.exe", "x", Some(r"C:\b\s.bin"), Some(r"C:\r\a.log")),
            format!(
                r#"cmd.exe /d /c if exist "C:\b\s.bin" (start "" /b "C:\a\p.exe" x{wait} & if exist "C:\r\a.log" (exit 0) else (exit 4)) else (start "" /b "C:\a\p.exe" x{wait} & exit 3)"#
            )
        );
        assert_eq!(
            spawn_command(r"C:\a\p.exe", "x", None, Some(r"C:\r\a.log")),
            format!(
                r#"cmd.exe /d /c start "" /b "C:\a\p.exe" x{wait} & if exist "C:\r\a.log" (exit 0) else (exit 4)"#
            )
        );
    }

    #[test]
    fn escapes_xml() {
        assert_eq!(xml_escape("a&<b>\"'"), "a&amp;&lt;b&gt;&quot;&apos;");
    }
}
