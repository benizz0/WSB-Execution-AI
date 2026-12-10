# Protocol

Two layers:

1. **Transport files**: two one-way byte streams stored in files inside the
   mapped folders (`tx/stream.bin` host to guest, `rx/stream.bin` guest to
   host). Their on-disk formats differ because the mapped-folder semantics
   differ by direction (see [benchmark.md](benchmark.md#phase-1-shared-filesystem-semantics)).
2. **Frames**: a binary framing carried by both streams.

All integers are little-endian. There is no implicit padding.

## 1. Transport files

### 1.1 Host to guest: `Log` format (`tx/stream.bin`)

The guest never sees a host file grow (measured: size frozen, appended bytes
never visible, even after 30 s, reopen, flush or `FILE_FLAG_NO_BUFFERING`).
It does see **in-place** writes when it reads with
`FILE_FLAG_NO_BUFFERING`. The host therefore pre-allocates the file (sparse,
so unused space costs no disk) and publishes a commit counter.

```
offset  size  field
0       4     magic "WSBL"
4       4     format version (u32) = 1
8       8     committed (u64): number of valid data bytes
16      8     !committed (u64): bitwise NOT of committed (torn-read check)
24      8     reserved, 0
32      N     data (N = capacity, fixed at creation)
```

Writer (host):

1. write the data bytes at `32 + committed`;
2. write bytes `[8..24)` (committed and its complement) in **one** 16-byte
   write.

Several host CLI processes may write: they serialize on `host.lock`
(`LockFileEx`) and re-read the header before appending.

Reader (guest):

- reads with `FILE_FLAG_NO_BUFFERING` through a 4 KiB-aligned bounce buffer;
- a header whose two counters do not match is a torn read: retry later;
- `committed > capacity` or `committed` going backwards: the stream is
  corrupt, the reader reports `Disconnected`;
- reaching `capacity` reports `LimitReached` (the session must be restarted;
  there is no ring buffer by design).

### 1.2 Guest to host: `Append` format (`rx/stream.bin`)

Guest appends are visible on the host (measured 50/50 records in every
writer/reader combination, ~6-8 ms lag). The file is a raw byte stream
written with `FILE_APPEND_DATA`; the host reads at its own offset. The host
reader never reads past the configured capacity, even if the guest writes
more (see [security.md](security.md#disk-saturation)).

### 1.3 Reader behaviour (both formats)

- Blocking `read` with optional deadline and cancellation flag. Partial
  reads are normal; `read_exact` loops.
- Polling: adaptive by default (1 ms, doubling up to 20 ms while idle, back
  to 1 ms on data). A fixed interval is selectable (`--poll-min-ms` =
  `--poll-max-ms`).
- Every second the reader re-checks the path: if the file was deleted or
  replaced (different volume serial / file index), it reports
  `Disconnected` (logical disconnection).
- Files are opened with `FILE_FLAG_OPEN_REPARSE_POINT` and must be regular
  files (no reparse point, no directory) with the expected identity.

## 2. Frame

```
offset  size  field
0       4     magic "WSBB"
4       1     version = 1
5       1     message type
6       2     flags (u16), must be 0 in version 1
8       4     stream id (u32)
12      4     payload length (u32)
16      len   payload
```

Decoding rules (any violation is fatal for the session, there is no
resynchronization):

- the magic is checked as soon as the first bytes arrive (a partial bad
  magic fails immediately);
- version must be 1, flags must be 0, type must be known;
- `payload length` must be `<= max_payload` (default 1 MiB, absolute
  maximum 16 MiB) **before** any allocation: the buffer only grows as bytes
  actually arrive.

Stream id `0` is the session stream (handshake, heartbeats, shutdown, session
errors). Non-zero ids identify one remote process each. The host allocates
ids from a counter stored in `host.lock` so that concurrent CLI processes never
reuse an id within a session.

## 3. Message types

| Type | Value | Direction | Stream | Payload |
|---|---|---|---|---|
| Hello | 0x01 | both | 0 | see 3.1 |
| Heartbeat | 0x02 | both | any | opaque bytes, echoed |
| Exec | 0x10 | host to guest | new id | see 3.2 |
| Stdin | 0x11 | host to guest | process | raw bytes |
| Stdout | 0x12 | guest to host | process | raw bytes |
| Stderr | 0x13 | guest to host | process | raw bytes |
| Exit | 0x14 | guest to host | process | see 3.3 |
| Kill | 0x15 | host to guest | process | empty |
| StdinEof | 0x16 | host to guest | process | empty |
| DesktopRequest | 0x20 | host to guest | new id | see 3.5 |
| DesktopData | 0x21 | guest to host | request | raw image bytes (chunk) |
| DesktopResult | 0x22 | guest to host | request | see 3.5 |
| Shutdown | 0x30 | both | 0 | empty (guest echoes it as acknowledgement) |
| Error | 0xFF | guest to host | any | see 3.4 |

### 3.1 Hello

```
0   u8   min_version
1   u8   max_version
2   u8   selected_version (0 in the host request)
3   u8   reserved
4   u32  pid
8   u32  max_payload
12  ..   info: UTF-8 text, at most 4096 bytes (informational, sanitized before display)
```

Negotiation: the host writes Hello first (`min=1, max=1`). The agent selects
`min(peer_max, own_max)` if it is `>= max(peer_min, own_min)` and answers
with Hello carrying `selected_version`; otherwise it answers
`Error(VersionMismatch)` and stops. The host rejects a selected version
outside its own range.

### 3.2 Exec

```
0   u8   mode: 0 = cmd, 1 = powershell, 2 = direct
1   u8   reserved, 0
2   u16  argc (1..=1024; exactly 1 for cmd and powershell)
4   u32  timeout_ms (0 = none), enforced by the agent
8   str  cwd ("" = agent default)
..  str  args[argc]
str = u32 length + UTF-8 bytes, length <= 32 KiB, no NUL byte
```

Trailing bytes are rejected. Execution:

- `cmd`: `%ComSpec% /d /s /c "<command>"`
- `powershell`: `powershell.exe -NoLogo -NoProfile -NonInteractive
  -ExecutionPolicy Bypass -EncodedCommand <base64(UTF-16LE)>`, with
  `$ProgressPreference='SilentlyContinue'` prepended (otherwise progress
  records are emitted as CLIXML on stderr).
- `direct`: program and arguments passed to `CreateProcess` with the MSVC
  quoting rules (no shell).

The host sends `StdinEof` right after `Exec` unless `--stdin` is used.

### 3.3 Exit

```
0  i32  exit code (-1 if unknown)
4  u8   reason: 0 Exited, 1 TimedOut, 2 Killed, 3 SpawnFailed, 4 ClientLost, 5 AgentShutdown
```

Exactly one `Exit` ends a process stream, after all of its `Stdout`/`Stderr`
frames.

### 3.4 Error

```
0  u16  code: 1 Protocol, 2 LimitReached, 3 SpawnFailed, 4 UnknownStream,
         5 VersionMismatch, 6 TransportLimit, 7 DuplicateStream,
         8 StdinOverflow, 9 DesktopFailed, 0xFFFF Other
2  ..   message: UTF-8, at most 4096 bytes
```

`Error(TransportLimit)` on stream 0 means the guest-to-host file is almost
full (the agent keeps an 8 KiB reserve to be able to say so) and stops
writing: the session must be restarted.

### 3.5 Desktop messages

Only used on the desktop channel (`tx\desktop.bin` / `rx\desktop.bin`,
`start --desktop`), with the same Hello handshake, Heartbeat and Shutdown.
The desktop agent handles one request at a time, in order.

Coordinates are **logical**: the primary screen scaled to the configured
width (`--desktop-width`, default 1280; aspect ratio kept, never scaled
up). Screenshots use the same space, so a point read on a screenshot can be
sent back unchanged. The agent maps it to physical pixels and refuses
points outside the logical screen.

`DesktopRequest`:

```
0  u8   op
1  u8[3] reserved, 0
4  ..   arguments (i32 coordinates within +-2^20):
        1 Info        -
        2 Screenshot  u8 format (0 PNG, 1 JPEG), u8 quality 1..=100, u8[2] 0
        3 Move        i32 x, i32 y
        4 Click       i32 x, i32 y, u8 button (0 left, 1 right, 2 middle), u8 count 1..=3, u8[2] 0
        5 Drag        i32 x1, i32 y1, i32 x2, i32 y2, u8 button, u8[3] 0
        6 Scroll      i32 x, i32 y, i32 notches (+-1..=100, positive = down/right), u8 horizontal 0|1, u8[3] 0
        7 Type        str (1..=16 KiB): Unicode text; \n = Enter, \t = Tab, \r ignored
        8 Key         u8 count 1..=6, u8 0, u16 virtual-key codes (1..=254): pressed in order, released in reverse
        9 Windows     -
       10 Activate    str (1..=256): title substring (case-insensitive) or 0x<handle>
```

`DesktopResult`:

```
0  u8   kind: 0 text, 1 image
1  u8[3] reserved, 0
text:  4  ..  UTF-8, at most 64 KiB (displayed sanitized)
image: 4  u8 format, u8[3] 0
       8  u32 width, u32 height (logical), u32 screen_width, u32 screen_height (physical)
       24 u32 data_len (1..=64 MiB)
```

An image is sent as `DesktopData` frames (at most `max_payload` bytes
each) followed by its `DesktopResult`. The host checks that the received
bytes add up to `data_len`, never buffers more than 64 MiB, and checks the
PNG/JPEG signature before writing the file the user asked for. Failures are
`Error(DesktopFailed)` on the request stream (for example "no input
desktop" when the remote desktop session is disconnected).

## 4. Liveness

- The CLI sends `Heartbeat` on its stream every 5 s; the agent echoes it.
  With no frame at all from the agent for 20 s, the CLI reports the agent
  as lost (exit code 125).
- The agent kills a process whose stream received no heartbeat for
  `--client-timeout` (default 30 s): a crashed or killed CLI does not leave
  orphan processes.
- `Shutdown` from the host: the agent kills every process (reason
  AgentShutdown), echoes `Shutdown`, then exits (and powers the sandbox off
  in manual mode).

## 5. CLI exit codes

| Code | Meaning |
|---|---|
| remote code | process exited normally |
| 124 | timeout (`--timeout`) |
| 125 | bridge error (agent lost, protocol error, transport limit) |
| 127 | the remote process could not be started |
| 130 | cancelled (Ctrl-C), remote process killed |
