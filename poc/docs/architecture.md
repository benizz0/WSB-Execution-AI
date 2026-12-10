# Architecture

One executable, `wsb-bridge.exe`, plays both roles:

- **host CLI** (`start`, `status`, `exec`, `stop`, `benchmark`, `diag`);
- **guest agent** (`agent`), copied into the session and started inside
  Windows Sandbox.

There is no network, no named pipe, no service: the only channel is a pair of
files in folders mapped into the sandbox.

```
 HOST                                           WINDOWS SANDBOX (guest)
 ----                                           -----------------------
 wsb-bridge exec ...  --+                        C:\bridge\agent\wsb-bridge.exe agent
 wsb-bridge exec ...  --+  host.lock               (runs as SYSTEM)
                        |  (serializes writers,         |
                        v   stream id counter)          |
 session\tx\stream.bin  ===== mapped READ-ONLY ====>  C:\bridge\tx\stream.bin
   (Log format, frames host -> guest)                    |  Exec/Stdin/Kill/...
                                                         v
                                                 RunningProcess (job object)
                                                   stdout/stderr pumps
                                                         |
 session\rx\stream.bin  <==== mapped READ-WRITE ====  C:\bridge\rx\stream.bin
   (Append format, frames guest -> host)              (+ agent.log, size-capped)
```

## Session directory

`%WSB_BRIDGE_HOME%` or `%USERPROFILE%\.wsb-bridge` (wsb.exe could not map
folders under `%LOCALAPPDATA%`, error 0x80070002 in our tests). The home
directory is created with a protected DACL (SYSTEM, Administrators, current
user only).

```
<home>\
  session.state            key=value, written atomically (tmp + rename)
  sessions\s-<time>-<pid>-<random>\
    sandbox.wsb            generated configuration (manual mode / reference)
    host.lock              writer lock, stream counter [0..4), rx checkpoint [8..16)
    agent\wsb-bridge.exe   copy of the current executable   -> C:\bridge\agent (RO)
    tx\stream.bin          host -> guest                     -> C:\bridge\tx    (RO)
    rx\stream.bin          guest -> host                     -> C:\bridge\rx    (RW)
    rx\agent.log           agent log, capped at 1 MiB
```

Only `rx\` is writable by the sandbox. The session root and the home are never
mapped.

Optional user folders (`start --map-ro DIR`, up to 16) are mapped read-only
as `C:\bridge\in\<folder name>` (name restricted to `[A-Za-z0-9._- ]`, `-2`,
`-3`... appended on collision). They are resolved first (links followed), must
be existing local directories below a drive root, and must neither contain
nor be inside the bridge home. They are never touched by the session
cleanup. `start --network` sets `<Networking>Default</Networking>` instead of
`Disable`. Both settings are recorded in `session.state` and shown by
`status`; they are refused with `--local`. Read-only mappings were verified to be enforced even for the SYSTEM
account inside the sandbox (writes, appends and deletes fail with error 5).

## Desktop agent (`start --desktop`)

Windows Sandbox started with `wsb start` has no interactive session: the
SYSTEM agent (session 0) cannot capture the screen or inject input. With
`--desktop`, after the main agent is ready:

1. `wsb connect --id <id>` (through `cmd /c start /min`) opens the remote
   desktop client `WindowsSandboxRemoteSession.exe` on the host, which logs
   on `WDAGUtilityAccount` (session 1);
2. `wsb exec --run-as ExistingLogin --command '"C:\bridge\agent\wsb-bridge.exe"
   desktop-agent --detach ...'` is retried until the session exists; the
   process re-launches itself without a console and returns;
3. the host waits for its Hello on `rx\desktop.bin`, then hides the client
   window (`ShowWindow(SW_HIDE)`: the session keeps rendering and accepting
   input).

```
 wsb-bridge desktop ...  --+  desktop.lock
                           v
 session\tx\desktop.bin  == RO ==>  C:\bridge\tx\desktop.bin
                                       wsb-bridge desktop-agent (session 1, WDAGUtilityAccount)
                                       GDI capture + GDI+ PNG/JPEG, SendInput, EnumWindows
 session\rx\desktop.bin  <== RW ==  C:\bridge\rx\desktop.bin (+ desktop.log)
```

The desktop channel has its own files (default limit 1 GiB, screenshots are
large) so that it never competes with `exec` output. Closing the client
disconnects the session (no input desktop); `desktop reconnect` runs
`wsb connect` again and hides the window once the agent has its desktop
back. The resolution is chosen by the client connection (2736x1111 here;
2752x1120 a moment after a reconnection): every screenshot carries the
screen size, and coordinates should come from a recent screenshot.

## Session lifecycle

`start` (default, `wsb` mode):

1. refuse if a live session exists; clean up a stale one;
2. create the session directory, copy the agent, create both transport files
   (fixed capacity, default 256 MiB, sparse for `tx`), write the host Hello;
3. `wsb start --raw --config <xml>` (networking, clipboard, printer, audio,
   video, vGPU disabled; three mappings);
4. `wsb exec --id <id> --run-as System --command 'cmd.exe /d /c start "" /b
   "C:\bridge\agent\wsb-bridge.exe" agent ...'` to start the agent detached
   (`wsb exec` waits for its process, and `ExistingLogin` is not available on
   a headless sandbox);
5. wait for the agent Hello (`--handshake-timeout`, 120 s by default,
   600 s with `--manual`).

`stop`: send Shutdown, wait for the echo, `wsb stop --id <id>` (only that id,
other sandboxes are never touched), wait until it disappears from
`wsb list`, then remove the session directory (non-recursive, see
[security.md](security.md)).

Other modes:

- `--manual`: no `wsb.exe`; the generated `sandbox.wsb` starts the agent with
  a `LogonCommand` (`--poweroff-on-shutdown`) and is opened with
  `WindowsSandbox.exe` (or by the user with `--no-launch`).
- `--local`: **testing only**, the agent runs on the host, no isolation. Used
  by the integration tests and for host-only baselines.

Only one session per home directory; `wsb.exe` is also given a single
sandbox. Several `exec` commands may run concurrently on one session.

## Host CLI (`exec`)

Each `exec` process opens the channel independently:

- writer: `tx/stream.bin` in shared mode, serialized by `host.lock`;
- reader: `rx/stream.bin` from the checkpoint saved in `host.lock`, keeping
  only frames of its own stream id;
- forwards stdin (`--stdin`) in chunks, prints stdout/stderr raw, or with
  control characters neutralized when the output is a terminal
  (`--raw-output` disables this);
- sends a Heartbeat every 5 s; Ctrl-C sends Kill and waits briefly for Exit.

## Guest agent

- Single instance per transport (named mutex).
- Main loop: read frames with a 250 ms deadline, dispatch, housekeeping
  (reap finished processes, kill processes whose client stopped sending
  heartbeats).
- A writer thread owns `rx/stream.bin`; process pumps send frames through a
  bounded channel (back-pressure instead of unbounded memory).
- Processes: `CREATE_SUSPENDED`, assigned to a job object with
  `KILL_ON_JOB_CLOSE`, then resumed (no grandchild escapes the job).
  stdout/stderr are pumped by two threads in 32 KiB chunks, stdin by a third
  one (at most 8 MiB queued). On exit, descendants holding the pipes get 2 s,
  then the whole job is terminated. At most 16 concurrent processes.

## Source layout

```
src/
  main.rs, lib.rs, cli.rs        argument parsing and dispatch
  protocol/frame.rs              frame and payload encoding/validation
  protocol/mod.rs                FrameReader / write_frame over the transport
  transport/file_stream.rs       Log and Append file transports
  guest/agent.rs, process.rs     agent loop, process execution
  guest/desktop.rs               desktop agent: capture, encoding, input, windows
  protocol/desktop.rs            desktop requests/results, key names, logical space
  host/desktop.rs                remote desktop client, desktop commands
  host/sandbox.rs                session layout, wsb.exe driver, cleanup
  host/client.rs                 start/status/exec/stop, HostChannel, run_stream
  diagnostics/fsprobe.rs         phase-1 shared-filesystem probe (diag fs)
  diagnostics/benchmark.rs       benchmark command
  win.rs                         small Win32 wrappers (windows-sys)
tests/
  protocol.rs, transport.rs      unit-level tests (no sandbox)
  integration.rs                 two-process tests with start --local
scripts/acceptance.ps1           acceptance scenarios against a real sandbox
scripts/desktop.ps1              desktop agent scenario against a real sandbox
```
