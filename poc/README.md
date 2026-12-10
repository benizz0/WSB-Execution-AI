# wsb-bridge (proof of concept)

This folder is the POC part of the repository; see the root
[README](../README.md) for the toolkit layout. Commands below run from this
folder.

> **Frozen.** This code, its scripts and its results are the measured
> reference behind [docs/benchmark.md](docs/benchmark.md). It is not
> developed further: the toolkit starts from a copy of it (`core/`,
> `agent/`, CLI). Only broken links may be fixed here.

Proof of concept: drive **Windows Sandbox** from the host through a
**file-based transport** over mapped folders. No TCP/UDP, no SMB, no named
pipe: networking stays disabled in the sandbox unless `start --network` is
given (the bridge itself never uses the network).

One static executable (Rust, `windows-sys` only, static CRT) acts as the host
CLI and as the agent inside the sandbox.

```
wsb-bridge start                       # ~4-5 s: sandbox + agent ready
wsb-bridge status
wsb-bridge exec whoami                 # the SYSTEM account of the sandbox
wsb-bridge exec "dir C:\"
wsb-bridge exec --shell powershell "1..10 | % { $_; Start-Sleep 1 }"   # streamed
wsb-bridge exec --timeout 2 "ping -n 30 127.0.0.1"                      # exit 124
wsb-bridge exec "exit 42"                                               # exit 42
wsb-bridge exec --direct cmd.exe /c echo direct
type input.txt | wsb-bridge exec --stdin "sort"
wsb-bridge benchmark
wsb-bridge stop                        # stops this sandbox only, deletes the session
```

Testing an installer or a configuration change:

```
wsb-bridge start --map-ro D:\installers          # visible as C:\bridge\in\installers (read-only)
wsb-bridge exec "C:\bridge\in\installers\setup.exe /quiet /norestart"
wsb-bridge exec "reg query HKLM\SOFTWARE\Vendor"
wsb-bridge exec "type C:\Windows\Temp\setup.log"
wsb-bridge stop                                  # everything done in the sandbox is discarded
wsb-bridge start --network                       # for installers that download components
```

Things to know for that use: commands run as SYSTEM (per-user installs and
HKCU settings land in the SYSTEM profile); installers must run silently (no
UI); a reboot inside the sandbox ends the session (use `/norestart`).

> **Security:** the sandbox is untrusted, the agent runs as SYSTEM inside it,
> and the bridge does not add isolation. Read [docs/security.md](docs/security.md),
> in particular the disk-saturation note.

## Requirements

- Windows 11 x64 with the *Windows Sandbox* feature enabled.
- `wsb.exe` (Windows Sandbox CLI, tested with 0.8.114.0) for the default
  mode. Without it, use `start --manual` (opens a generated `.wsb` file).
- No administrator rights needed.
- To build: Rust (edition 2024) with the MSVC toolchain.

## Build and test

```
cargo build --release          # target\release\wsb-bridge.exe, static CRT
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test                     # protocol, transport, two-process integration
.\scripts\acceptance.ps1       # real sandbox scenarios (start ... stop)
.\scripts\desktop.ps1          # real sandbox desktop scenario (start --desktop)
```

The integration tests use `start --local`, which runs the agent **on the
host** (no isolation) with harmless commands; they do not need Windows
Sandbox. `tests/desktop.rs` runs the desktop agent on the host with
read-only requests (info, screenshot, window list), never input. Sandbox
behaviour is covered by `scripts/acceptance.ps1`, `scripts/desktop.ps1`,
`wsb-bridge diag fs` and `wsb-bridge benchmark`.

## How it works

- `session\tx\stream.bin` (host to guest, mapped read-only) and
  `session\rx\stream.bin` (guest to host, mapped read-write).
- The guest never sees a host file grow, but sees in-place writes when it
  reads with `FILE_FLAG_NO_BUFFERING`: host-to-guest uses a pre-allocated log
  with a commit counter; guest-to-host is a plain append-only file.
- Frames: 16-byte header (`WSBB`, version, type, flags, stream id, length) +
  payload; one stream id per remote process; heartbeats in both directions.
- Remote processes run in job objects (tree kill on timeout, Kill, client
  loss or shutdown); stdout and stderr are forwarded raw and separately.

Details: [architecture](docs/architecture.md), [protocol](docs/protocol.md),
[security](docs/security.md), [measurements and transport choice](docs/benchmark.md),
[production plan for the MCP toolkit and skill](../docs/toolkit.md)
([French](../docs/toolkit.fr.md)).

## Commands

Run `wsb-bridge help`. Main options:

| Command | Options |
|---|---|
| `start` | `--manual`, `--no-launch`, `--local` (tests only), `--poll-min-ms`, `--poll-max-ms`, `--max-file-size`, `--max-payload`, `--handshake-timeout`, `--client-timeout`, `--map-ro DIR` (repeatable), `--network`, `--desktop`, `--desktop-width`, `--desktop-max-file-size` |
| `desktop` | `info`, `screenshot [-o FILE] [--format png\|jpeg] [--quality N]`, `move X Y`, `click X Y [--button ...] [--double\|--triple]`, `drag X1 Y1 X2 Y2`, `scroll X Y N [--horizontal]`, `type TEXT\|--stdin`, `key COMBO`, `windows`, `activate TITLE\|0xHANDLE`, `reconnect`, `show`, `hide` |
| `exec` | `--shell cmd\|powershell`, `--direct`, `--timeout`, `--cwd`, `--stdin`, `--raw-output` |
| `benchmark` | `--intervals`, `--sizes`, `--iterations`, `--quick` |
| `diag fs` | `--local`, `--keep` |

Exit codes of `exec`: remote exit code, 124 timeout, 125 bridge error,
127 spawn failure, 130 cancelled.

State lives in `%WSB_BRIDGE_HOME%` or `%USERPROFILE%\.wsb-bridge`.

## Desktop (screen capture, mouse, keyboard)

`start --desktop` also starts a **desktop agent** in the sandbox user
session, for "computer use" style automation (e.g. clicking through an
installer that has no silent mode):

```powershell
wsb-bridge start --desktop --map-ro D:\installers
wsb-bridge desktop screenshot -o shot.png      # 1280-px wide by default
wsb-bridge desktop key win+r
wsb-bridge desktop type "C:\bridge\in\installers\setup.exe"
wsb-bridge desktop key enter
wsb-bridge desktop windows
wsb-bridge desktop click 640 410              # coordinates read on the screenshot
```

How: the sandbox only has an interactive desktop while a remote desktop
client is connected. `start --desktop` runs `wsb connect` (client window
minimized, then hidden), starts `wsb-bridge desktop-agent` with
`wsb exec --run-as ExistingLogin` (user `WDAGUtilityAccount`, high
integrity: UAC is off in the sandbox) and talks to it through a second pair
of transport files. Coordinates and screenshots share one logical space
(`--desktop-width`, default 1280). If the client is closed (for example
from Task Manager), input and capture fail with "no input desktop" until
`wsb-bridge desktop reconnect` (about 2 s; the resolution may change after
it, so take a new screenshot). `desktop show` makes the client
window visible to watch the session; closing it disconnects the desktop.

## Limits (by design for this POC)

- One session at a time per home directory; no reconnection after the
  sandbox stops.
- Desktop: primary screen only, resolution chosen by the remote desktop
  client (it changed after a reconnection in our tests), no clipboard, no accessibility tree (pixels only); the desktop
  agent is not restarted if it dies.
- Fixed-size transport files (256 MiB per direction by default, no ring
  buffer): when full, the session must be restarted.
- No PTY/ConPTY (interactive programs that need a console will not behave),
  no file transfer API, no encryption, no compression.
- Output is raw bytes in the sandbox code page (e.g. OEM 850 for `cmd`
  built-ins on a French system).

## License

MIT, see [LICENSE](../LICENSE).
