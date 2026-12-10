# Security notes

wsb-bridge is a proof of concept. It **does not strengthen** the isolation of
Windows Sandbox; at best it avoids weakening it. Read this before using it on
anything that matters.

## Trust model

- The **host** is trusted. The **sandbox is not**: once a command runs in it,
  everything inside (agent included) must be considered compromised.
- The agent runs as **SYSTEM inside the sandbox** (`wsb exec --run-as
  System`; manual mode uses the logged-on sandbox user). Commands sent through
  the bridge therefore have full control of the sandbox. This does not give
  them access to the host beyond what the sandbox already exposes.
- The protocol is **not a trust boundary inside the sandbox**: any process in
  the sandbox can write to `C:\bridge\rx` and forge frames (Stdout, Exit,
  Error...). The host must, and does, treat every received byte as untrusted
  data. Conversely the host-to-guest channel is not authenticated either:
  anything in the sandbox can read it.
- No confidentiality, no integrity protection, no encryption (out of scope).

## What the sandbox can reach

| Path (guest) | Host folder | Access |
|---|---|---|
| `C:\bridge\agent` | `session\agent` | read-only |
| `C:\bridge\tx` | `session\tx` | read-only |
| `C:\bridge\rx` | `session\rx` | **read-write** |
| `C:\bridge\in\<name>` | folders given with `--map-ro` | read-only |

Measured in the sandbox: writes, appends and deletes in the read-only
mappings fail with error 5 even for SYSTEM. No parent folder is mapped
read-write. Networking, clipboard redirection, printer, audio/video input
and vGPU are disabled in the generated configuration (`ping 1.1.1.1` fails
and no IPv4 address other than loopback exists inside the sandbox, see
`scripts/acceptance.ps1`).

Opt-in settings that widen what the sandbox can reach:

- `--map-ro DIR`: the sandbox can read everything below `DIR` (and run it).
  Map a folder that holds only what the test needs, not a whole profile or
  drive (drive roots are refused). Folders that contain or are inside the
  bridge home are refused, so session files stay out of reach.
- `--network`: Windows Sandbox default networking (NAT). The sandbox can then
  reach the LAN, the Internet and possibly services listening on the host.
  This does not change the bridge transport, which stays file-based.
  `start` prints a warning and `status` shows `network: ENABLED`.

These options suit the intended use (testing installers and configuration
changes); they are not appropriate for running hostile code.

## Desktop agent (`--desktop`)

- The desktop agent runs as `WDAGUtilityAccount` at **high integrity** (UAC
  is disabled in the sandbox): whatever it is told to click or type has
  full control of the sandbox, like `exec`.
- On the host, `start --desktop` runs `wsb connect`, i.e. the remote desktop
  client shipped with Windows Sandbox. The bridge does not enable clipboard,
  printer, audio or video redirection (still disabled in the generated
  configuration). The bridge only finds the client window by process name
  and shows, minimizes or hides it; it never sends input to host windows.
- Screenshots are untrusted data: the host bounds them (64 MiB, declared
  length, PNG/JPEG signature), writes them only to the path chosen by the
  user and never decodes them. Whatever displays or analyzes them later
  (image viewer, model) parses attacker-controlled image data.
- Text from the desktop (window titles, info) is sanitized before display.
- The desktop transport files are another sandbox-writable file
  (`rx\desktop.bin`, 1 GiB limit by default): the disk-saturation note below
  applies to them too.

## Handling of untrusted data on the host

- **Data channel only**: the host never executes, loads or interprets
  anything coming from `rx`. The only frames it acts on are Hello,
  Heartbeat, Stdout, Stderr, Exit, Error, Shutdown and the desktop
  DesktopData/DesktopResult, and only as data (display, exit code, image
  file written where the user asked). There is no message that makes the host open a
  path, run a command or load code. Paths are always chosen by the host.
- **Strict parsing**: fixed binary header, magic/version/flags/type checked,
  payload length checked against `max_payload` before any allocation, payload
  structures validated field by field (counts, lengths, UTF-8, trailing
  bytes). The first invalid frame ends the session (no resynchronization). No
  generic deserialization framework is used.
- **Bounded resources**: frame size (1 MiB default), transport file size
  (256 MiB default, the host reader never reads past it), stdin queue (8 MiB),
  remote processes (16), Hello/Error text (4 KiB), agent log (1 MiB).
- **Stream isolation**: a CLI only accepts frames of the stream id it
  allocated; frames for other ids are ignored.
- **Terminal output**: when stdout/stderr is a terminal, C0 controls (except
  tab/CR/LF), ESC, DEL and UTF-8 encoded C1 controls are replaced, so remote
  output cannot drive the terminal (escape sequences, title changes,
  hyperlinks...). `--raw-output` disables this and should only be used when
  redirecting to a file or another program. Text fields (agent info, error
  messages) are always sanitized.
- **Timeouts everywhere**: handshake (host 120 s, agent 60 s), peer silence (20 s), local
  deadline (remote timeout + 15 s), shutdown acknowledgement, process
  timeout.

## Files, links and cleanup

- Transport files are opened with `FILE_FLAG_OPEN_REPARSE_POINT`; they must be
  regular files, not reparse points, with the volume serial and file index
  recorded at creation. A deleted or replaced file ends the session.
- Cleanup never recurses into a sandbox-writable tree: the three session
  sub-folders are emptied **non-recursively**; a reparse point (symlink,
  junction) is deleted as a link, its target is never followed; an unexpected
  sub-directory is left in place and reported. Only the known session root is
  then removed.
- The home directory is created with a protected DACL (SYSTEM,
  Administrators, current user). An already existing home is not modified.
- `stop` only stops the sandbox id recorded for the session; other sandbox
  instances are never touched.

## Disk saturation

The size limits are enforced by the bridge, **not by the file system**. A
compromised sandbox can append to `rx\stream.bin` (or create other files in
`rx\`) until the host volume is full: the host reader stops at the limit,
but the writes still consume disk space. There is no quota. Mitigations, not
implemented: put the home directory on a dedicated volume or VHD with a fixed
size, or use NTFS quotas for a dedicated account.

## Local test mode

`start --local` runs the agent **on the host**, without any isolation. It
exists for automated tests and host-only measurements only.

## Known limitations

- Sandbox output is untrusted: do not feed it into anything that interprets it
  (shell, script, parser with side effects) without validation.
- The agent copies the host executable into the sandbox; a compromised
  sandbox can read it (it contains no secret).
- The agent log is written in `rx\` and is therefore attacker-controlled once
  the sandbox is compromised; it is only displayed sanitized.
- Windows Sandbox itself, `wsb.exe` and the mapped-folder implementation are
  part of the trusted computing base; their vulnerabilities are not
  mitigated by this tool.
