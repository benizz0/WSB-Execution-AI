//! Windows Sandbox management: session directories, `.wsb` configuration
//! and the `wsb.exe` command line (Windows 11 24H2+ / Windows Sandbox CLI).

use std::fs;
use std::io;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

use crate::win;

/// Mount points inside the sandbox.
pub const GUEST_AGENT_DIR: &str = r"C:\bridge\agent";
pub const GUEST_TX_DIR: &str = r"C:\bridge\tx";
pub const GUEST_RX_DIR: &str = r"C:\bridge\rx";
pub const GUEST_AGENT_EXE: &str = r"C:\bridge\agent\wsb-agent.exe";
/// Parent of the extra read-only folders (`start --map-ro`).
pub const GUEST_INPUT_DIR: &str = r"C:\bridge\in";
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
    let mut used = Vec::new();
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
    let until = Instant::now() + retry_for;
    loop {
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
            Ok(_) => return Ok(()),
            Err(_) if Instant::now() < until => std::thread::sleep(Duration::from_millis(500)),
            Err(e) => return Err(e),
        }
    }
}

/// Start `program args` detached inside the sandbox (`wsb exec` waits for
/// the process it starts, `start /b` returns immediately).
pub fn wsb_spawn_detached(id: &str, program: &str, args: &str) -> Result<(), String> {
    let cmd = format!("cmd.exe /d /c start \"\" /b \"{program}\" {args}");
    wsb_exec_system(id, &cmd, Duration::from_secs(60))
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

fn is_reparse(md: &fs::Metadata) -> bool {
    md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// Remove the top-level entries of one session sub-directory without ever
/// recursing or following links. Returns the entries left behind.
fn clean_flat_dir(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut left = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(left),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let path = entry?.path();
        let md = fs::symlink_metadata(&path)?;
        let res = if is_reparse(&md) {
            // Delete the link itself; the target is never touched.
            if md.is_dir() {
                fs::remove_dir(&path)
            } else {
                fs::remove_file(&path)
            }
        } else if md.is_file() {
            fs::remove_file(&path)
        } else {
            // A real sub-directory: never recurse into sandbox-writable trees.
            Err(io::Error::other("unexpected directory"))
        };
        if res.is_err() {
            left.push(path);
        }
    }
    Ok(left)
}

/// Delete a session directory. Retries for a while because the sandbox may
/// still hold handles right after being stopped.
pub fn cleanup_session(layout: &SessionLayout, retry_for: Duration) -> Result<(), String> {
    let until = Instant::now() + retry_for;
    loop {
        let mut left = Vec::new();
        for d in [layout.agent_dir(), layout.tx_dir(), layout.rx_dir()] {
            match clean_flat_dir(&d) {
                Ok(l) => left.extend(l),
                Err(e) => left.push(d.join(format!("<{e}>"))),
            }
            if d.exists() && fs::remove_dir(&d).is_err() {
                left.push(d);
            }
        }
        for f in [
            layout.wsb_file(),
            layout.lock_file(),
            layout.desktop_lock_file(),
        ] {
            if f.exists() && fs::remove_file(&f).is_err() {
                left.push(f);
            }
        }
        if left.is_empty() {
            return match fs::remove_dir(&layout.root) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(format!("cannot remove {}: {e}", layout.root.display())),
            };
        }
        if Instant::now() >= until {
            let list: Vec<String> = left.iter().map(|p| p.display().to_string()).collect();
            return Err(format!("could not remove: {}", list.join(", ")));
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
        for d in [&home, &a, &b, &odd] {
            fs::create_dir_all(d).unwrap();
        }
        fs::create_dir_all(home.join("sessions")).unwrap();
        fs::write(t.join("file.txt"), b"x").unwrap();

        let m = resolve_read_only_maps(&[a.clone(), b.clone(), odd.clone()], &home).unwrap();
        assert_eq!(m[0].guest, r"C:\bridge\in\Setup Files");
        assert_eq!(m[1].guest, r"C:\bridge\in\setup files-2");
        assert_eq!(m[2].guest, r"C:\bridge\in\x_y_z");
        assert!(!m[0].host.to_string_lossy().starts_with(r"\\?\"));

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
        assert_eq!(x.matches("<MappedFolder>").count(), 3);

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

    #[test]
    fn escapes_xml() {
        assert_eq!(xml_escape("a&<b>\"'"), "a&amp;&lt;b&gt;&quot;&apos;");
    }
}
