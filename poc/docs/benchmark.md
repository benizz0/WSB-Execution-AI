# Measurements and transport choice

All numbers below were **measured** on one machine (Windows 11 Pro
10.0.26200 x64, Windows Sandbox CLI `wsb.exe` 0.8.114.0) on 2026-12-02.
They are single runs, not statistically robust benchmarks; expect variation
across machines and runs. Each table states where it was measured:

- **WINDOWS SANDBOX**: one end on the host, the other inside the sandbox,
  through the mapped folders;
- **HOST-ONLY**: both ends on the host (local folders), given as a baseline.
  These numbers say **nothing** about the sandbox.

Reproduce: `wsb-bridge diag fs` (sandbox) / `wsb-bridge diag fs --local`
(host-only) write a report in the home directory; `wsb-bridge benchmark`
writes `benchmark-<timestamp>.md` there.

## Phase 1: shared-filesystem semantics

`diag fs` runs a lock-step probe: the host and the guest synchronize through
barrier files and test each property in both directions. "h2g" = written on
the host, read in the guest; "g2h" = the opposite. Reader modes: persistent
handle, reopen for each read, persistent handle with
`FILE_FLAG_NO_BUFFERING`. 50 records per case.

Lag values are computed from host and guest clocks and are approximate
(clock offset and timer granularity; small negative values occur).

### Visibility

| Case | WINDOWS SANDBOX | HOST-ONLY |
|---|---|---|
| h2g **append** (any writer: persistent, flush, reopen; any reader) | **0/50** records visible; size seen by guest stays 0 | 50/50 |
| h2g append, 30 s wait (handle size, path size, fresh open, NO_BUFFERING read) | **never** visible | visible after < 1 ms |
| h2g 4 MiB single write, guest reader | 0 bytes in 15 s | 4 MiB in 1 read, 1.5 ms |
| h2g **in-place** write, buffered persistent reader | 0-1/50 (stale cache) | 50/50 |
| h2g in-place write, reopen reader | 0-1/50 | 50/50 |
| h2g in-place write, **NO_BUFFERING** reader | **50/50**, lag p50 < 0 / max 2 ms (plain write), max 1.8 ms (write+flush), p50 10.4 / max 12.4 ms (mmap writer) | 50/50 |
| g2h append, all 9 writer/reader combinations | **50/50**, lag p50 up to 9.7 ms, max 2.1-24.8 ms | 50/50 |
| g2h in-place write, persistent reader | 50/50, lag p50 5.1 ms, max 6.2 ms | 50/50 |
| g2h 4 MiB write, host reader | complete in 9.5 ms (2 reads) | 5.6 ms (1 read) |

Torn records (partially visible writes) were never observed (0 in all
in-place cases).

### Costs

| Operation | WINDOWS SANDBOX | HOST-ONLY |
|---|---|---|
| host write 64 B, persistent handle | mean 0.05 ms | 0.04 ms |
| host write + `FlushFileBuffers` | mean 3.6-3.7 ms | 3.4-3.5 ms |
| guest write 64 B, persistent handle | mean 0.72-0.77 ms | 0.05-0.09 ms |
| guest write + flush | mean 5.2-5.9 ms | 3.4-3.6 ms |
| guest open+write+close | mean 3.1-3.7 ms | 0.3-0.4 ms |
| barrier (open/read/close polling, 2 ms) wait p50 | 3.8 ms (host), 4.0 ms (guest) | 2.1-2.4 ms |

### Sharing, locks, notifications, delete/replace, mmap

| Property | WINDOWS SANDBOX |
|---|---|
| share mode 0 by guest, host open read/write | error 32 (enforced) |
| share mode 0 by host, guest open read | error 32 (enforced) |
| guest opened without FILE_SHARE_DELETE, host delete | error 32 |
| byte-range locks across the boundary | enforced both ways (try-lock would block, read of locked range error 33) |
| `ReadDirectoryChangesW` | works both ways (notification < 1 ms after the barrier) |
| guest write/append/delete in a read-only mapping | error 5 (also as SYSTEM) |
| host deletes a file the guest holds open | ok; guest keeps reading old handle; guest open by path: error 2 |
| host renames over a file the guest holds open | error 32 (host-only: ok) |
| guest deletes a file the host holds open | "ok" but delete pending: path still exists, host open by path fails with error 5 |
| guest renames over a file the host holds open | error 5 |
| host mmap write, guest mmap view / ReadFile | visible without flush (0.4 ms) |
| guest mmap write, host view / ReadFile | **not visible** without flush within 2 s; visible after `FlushViewOfFile` (2.7 ms) |

### Round trip through the chosen transport (64-byte message)

Host writes a Log record, guest (NO_BUFFERING reader) echoes it to an Append
file, host reads it. 290 round trips each.

| Polling | WINDOWS SANDBOX | HOST-ONLY |
|---|---|---|
| 1 ms sleep | min 1.08, p50 3.06, p95 4.64, p99 5.08, max 7.98 ms | min 1.05, p50 1.65, p95 3.45, p99 4.78, max 13.20 ms |
| busy (yield, 0 ms) | min 0.50, p50 0.95, p95 1.67, p99 2.95, max 3.27 ms | min 0.18, p50 0.41, p95 0.71, p99 2.24, max 2.33 ms |

## Transport choice

Candidates and verdict (WINDOWS SANDBOX results):

| Option | Verdict |
|---|---|
| Append-only file in both directions | **rejected**: host appends are never visible in the guest |
| One file per message / rename-into-place | rejected: guest cannot rename over a host-held file (error 5), host sees pending deletes, open/close costs 3-4 ms per message in the guest, directory churn |
| Directory notifications as the only signal | not needed: polling is cheap and simpler; notifications kept as a possible optimization |
| Memory-mapped shared file | rejected for g2h (needs `FlushViewOfFile` anyway, no benefit), h2g possible but no gain over in-place writes + NO_BUFFERING |
| Locks / share modes as signalling | rejected: work, but add blocking failure modes for no gain |
| **h2g: pre-allocated log with commit counter, guest NO_BUFFERING reads; g2h: append-only file** | **chosen**: only combination with 50/50 visibility in both directions, no flush needed on either side, one file per direction, no rename/delete during the session, torn reads detectable (counter + complement) |

Consequences: fixed capacity per session (no ring buffer, as required),
sparse pre-allocation on the host side, aligned unbuffered reads in the guest
(each poll costs a real read through the mapping).

Polling default: adaptive 1 ms to 20 ms (exponential back-off when idle,
reset to 1 ms on data). Busy polling halves latency but burns a core;
measured costs are below.

## Phase 2: `wsb-bridge benchmark`

Run with a live session (`wsb-bridge start`, release build, default options).
For each polling interval, the host starts a `bench-echo` process **inside
the sandbox through the bridge** (so it exercises `exec` too); that process
echoes messages from a dedicated Log file (NO_BUFFERING reads) to a dedicated
Append file. Both ends poll with the **fixed** interval under test.

- RTT: one message at a time, 50 round trips per size (10 for 1 MiB).
- Throughput: 64 MiB in 64 KiB messages, writer and reader pipelined; the
  figure is the echoed volume (every byte crosses the boundary twice).
- msg/s: 5000 messages of 64 B written in one batch, echoed one by one.
- CPU: `GetProcessTimes` of the host benchmark process and of the guest echo
  process. Idle = 3 s with nothing to read. The per-size "host CPU %" column
  covers short intervals and is limited by the 15.6 ms accounting granularity
  (0.0 means "below resolution", not "free").

### WINDOWS SANDBOX: round-trip time (ms) by polling interval and size (p50 / p95 / max)

| size | 1 ms | 5 ms | 10 ms | 25 ms | 50 ms | 100 ms |
|---|---|---|---|---|---|---|
| 1 B | 3.16 / 4.76 / 9.61 | 10.44 / 11.20 / 11.23 | 10.56 / 21.16 / 21.33 | 25.58 / 51.37 / 52.77 | 50.59 / 151.32 / 261.06 | 100.49 / 200.83 / 302.66 |
| 64 B | 3.18 / 4.96 / 9.25 | 5.66 / 11.15 / 11.27 | 10.51 / 21.07 / 21.17 | 25.54 / 165.06 / 204.73 | 50.51 / 100.99 / 101.10 | 100.56 / 200.87 / 201.37 |
| 256 B | 3.15 / 4.82 / 4.95 | 6.80 / 11.18 / 17.51 | 10.61 / 21.00 / 21.07 | 25.52 / 50.98 / 52.04 | 50.50 / 100.56 / 201.16 | 100.51 / 103.88 / 200.94 |
| 1 KiB | 3.18 / 6.27 / 6.66 | 5.72 / 11.25 / 15.76 | 10.55 / 21.06 / 21.17 | 25.43 / 51.09 / 51.23 | 50.49 / 100.49 / 101.86 | 100.56 / 102.37 / 201.10 |
| 4 KiB | 3.17 / 4.88 / 6.29 | 10.34 / 11.18 / 11.27 | 10.63 / 21.06 / 21.09 | 25.53 / 51.19 / 52.73 | 50.51 / 100.80 / 101.93 | 100.54 / 200.79 / 200.90 |
| 64 KiB | 5.90 / 7.65 / 19.60 | 10.68 / 11.25 / 11.48 | 10.66 / 22.76 / 84.23 | 25.59 / 51.21 / 51.36 | 50.66 / 101.41 / 103.10 | 100.66 / 201.28 / 205.95 |
| 1 MiB | 19.79 / 24.69 / 24.69 | 22.37 / 30.79 / 30.79 | 22.17 / 32.36 / 32.36 | 52.06 / 57.83 / 57.83 | 51.57 / 103.30 / 103.30 | 102.13 / 201.79 / 201.79 |

Minimum RTT tracks the interval (1.39-1.58 ms at 1 ms, ~5.1 at 5 ms,
~10.1 at 10 ms, ...). With a fixed interval, a message waits for the next
poll on each side, so RTT is between 1x and 2x the interval (3x rarely).

### WINDOWS SANDBOX: throughput, message rate, CPU, memory

| interval | echoed MiB/s (64 KiB msgs) | msg/s (64 B) | host idle CPU % | guest idle CPU % | guest active CPU % |
|---|---|---|---|---|---|
| 1 ms | 18.9 (302 msg/s) | 691 | 4.69 | 4.16 | 8.96 |
| 5 ms | 18.4 (294 msg/s) | 741 | 0.52 | 1.04 | 7.35 |
| 10 ms | 19.2 (307 msg/s) | 648 | 1.04 | 0.52 | 5.91 |
| 25 ms | 19.4 (311 msg/s) | 783 | 0.52 | 0.52 | 5.10 |
| 50 ms | 19.7 (316 msg/s) | 604 | 0.52 | 0.00 | 4.33 |
| 100 ms | 19.6 (314 msg/s) | 799 | 0.52 | 0.00 | 2.47 |

CPU percentages are of one core. Memory: guest echo process peak working set
~6.5 MiB (private ~2.1 MiB); host benchmark process peak working set 8.2 MiB
(private 3.0 MiB).

Throughput (~19 MiB/s echoed) and message rate (600-800 msg/s) do not depend
on the polling interval once the pipeline is full: they are bound by the
per-operation cost of the mapped folder (a guest write costs ~0.7 ms, an
unbuffered guest read is a real round trip to the host file), not by
polling. Batching several frames per write would raise the message rate; it
was not needed for this POC.

### WINDOWS SANDBOX: through the agent (heartbeat echo)

Host CLI reader adaptive 1-20 ms, agent adaptive 1-20 ms (defaults), 50 round
trips:

| payload | min | p50 | p95 | max (ms) |
|---|---|---|---|---|
| 0 B | 1.57 | 4.13 | 8.05 | 8.92 |
| 64 B | 1.48 | 4.15 | 8.54 | 8.62 |
| 1 KiB | 1.56 | 4.18 | 8.83 | 8.93 |
| 64 KiB | 3.74 | 8.44 | 16.99 | 17.44 |

### WINDOWS SANDBOX: end-to-end commands (release build, `scripts/acceptance.ps1`)

| Scenario | Result |
|---|---|
| `start` (wsb.exe start + agent + handshake) | 4.6 s (earlier run: 3.9 s, of which `wsb start` 3.0 s) |
| `status` heartbeat RTT | 8.4-16.7 ms (single samples) |
| `exec whoami` / `hostname` / `dir C:\` (cmd) | 0.08-0.16 s wall time, exit 0 |
| `exec --shell powershell "exit 7"` | 2.5 s (PowerShell start-up), exit 7 |
| `exec --timeout 2 "ping -n 30 127.0.0.1"` | exit 124 after 2.08 s |
| `exec "exit 42"` | exit 42 |
| nonexistent program (`--direct`) | exit 127 with the remote error message |
| streaming `1..10 \| % { $_; Start-Sleep 1 }` | lines arrive at t = 1.44, 3.33, 4.33 ... 11.36 s (one per second after start-up) |
| network | no IPv4 address except loopback; `ping 1.1.1.1`: "general failure" |
| `stop` | 1.5 s; sandbox gone from `wsb list`; session directory deleted |

### WINDOWS SANDBOX: `--map-ro` and `--network`

| Scenario | Result |
|---|---|
| `start --map-ro <dir>\installers --map-ro <dir2>\Installers` | started in 3.8 s; mounted as `C:\bridge\in\installers` and `C:\bridge\in\Installers-2`; shown by `status` |
| read a mapped file, run a mapped `.cmd` (writes an HKLM value), `reg query` | content correct, exit 0, value present |
| `echo x> C:\bridge\in\installers\w.txt` | "access denied", exit 1, nothing created on the host |
| mapped folders after `stop` | intact (not part of the cleanup) |
| folder under `%LOCALAPPDATA%\Temp` with `--map-ro` | mapped and readable (only the bridge home was seen to fail there) |
| `start --network` | IPv4 172.22.x.x assigned; `curl https://www.microsoft.com/` returns 200 |
| default (no `--network`) | `ping 1.1.1.1` fails |

### WINDOWS SANDBOX: desktop agent (`start --desktop`, release build)

Measured on 2026-12-03, first with manual commands, then with
`scripts/desktop.ps1` (3 runs: the first one exposed a start-up race, fixed
below; the next two passed all 25 checks). Session resolution 2736x1111 at
the first client connection, logical space 1280x520.

Findings that changed the implementation:

- right after the desktop agent's Hello, the session sometimes has no input
  desktop yet (requests failed with "no input desktop" for about a second):
  `start --desktop` now waits until the agent reports the `Default` input
  desktop before returning (and so does `desktop reconnect`);
- `desktop reconnect` (and any client started later) inherited the CLI's
  output pipe: a caller reading the CLI output waited for the client to
  exit. Standard handles are no longer inheritable before `wsb connect`;
- after a reconnect the session resolution changed a moment later, from
  2736x1111 to 2752x1120 (seen in 2 runs out of 3; logical space 1280x521):
  coordinates must come from a screenshot taken after the reconnection
  (every screenshot reports the screen size).

| Step / scenario | Result |
|---|---|
| `start --desktop` | sandbox started in 3.3-5.1 s; client window 1.0-1.3 s after `wsb connect`; desktop agent ready 7.0-8.2 s after the connect; total 13.4-13.5 s |
| `desktop key win+r`, `type cmd`, `key enter`, `type "echo héllo from wsb-bridge & ver"`, `key enter` | Run dialog, cmd opened, text typed with the accent, command executed (seen on the screenshot) |
| `type --stdin` with several lines | each line executed in cmd (`\n` sent as Enter) |
| `drag` of the cmd title bar | window moved (48,48 to 448,148 in logical coordinates, reported by `desktop windows`); a drag inside the console selects text instead, as for a user |
| `click 20 15 --double` (Recycle Bin icon) | Explorer window opened |
| `click --button right` on the desktop, `click` on Start | context menu, Start menu (screenshots) |
| `scroll 760 260 -5` over cmd | console buffer scrolled up 15 lines |
| `activate cmd.exe` | cmd back in the foreground |
| `windows` | window handles, pids, logical positions consistent with the screenshots |
| client process killed on the host | requests fail with "no input desktop (error 5) ... run `wsb-bridge desktop reconnect`"; `status` shows `desktop client: NOT CONNECTED` |
| `desktop reconnect` | client reopened in 1.0 s, desktop usable after 1.9-2.1 s; windows and typed text preserved |
| `desktop show` / `hide` | client window visible / hidden (`status` reflects it) |
| `stop` | desktop agent and agent acknowledged shutdown; sandbox stopped; total 1.9 s |

Latency of complete CLI invocations (process start included), 20 runs
each, p50 (min-max):

| Command | Time | Size |
|---|---|---|
| `desktop info` | 42 ms (32-81) | - |
| `desktop move` | 42 ms (33-56) | - |
| `desktop screenshot` PNG 1280x520 | 185 ms (147-211) | 1 543 834 B |
| `desktop screenshot --format jpeg` (quality 80) | 113 ms (82-127) | 179 415 B |
| same, quality 50 | 124 ms (101-139) | 109 654 B |

Screenshot size depends on the content (photo wallpaper here). After ~75
screenshots the desktop guest-to-host file was 40 MB: with the 1 GiB
default limit, a session holds roughly 700 such PNG or 6000 JPEG
screenshots before it must be restarted.

Host-only test (`tests/desktop.rs`, desktop agent on the host, read-only
requests): PNG 640x268 207 216 B in 156 ms, JPEG 20 840 B in 53 ms.

### WINDOWS SANDBOX: failure scenarios (`scripts/robustness.ps1`)

| Scenario | Result |
|---|---|
| agent killed inside the sandbox during `exec` | CLI exit 125 after 22.2 s ("agent not responding: no answer for 20s"); `stop` then succeeds in 11.5 s (no Shutdown ack, sandbox stopped anyway) |
| CLI killed during `exec` (`--client-timeout 5`) | agent logs "client lost" and kills the remote process 3.1 s after the kill was observed; next `exec` works (exit 3) |
| 64 KiB transport files, 300 000 bytes of output | exit 125 "guest-to-host transport limit reached (57151 bytes)"; 55 808 bytes delivered; `stop` succeeds |

### HOST-ONLY baseline (same benchmark, `start --local`, NOT a sandbox measurement)

| interval | RTT 64 B p50 / p95 / max | RTT 1 MiB p50 | echoed MiB/s | msg/s (64 B) | guest-side idle CPU % |
|---|---|---|---|---|---|
| 1 ms | 1.73 / 3.44 / 4.13 | 14.76 | 32.5 | 4850 | 3.64 |
| 5 ms | 5.55 / 134.76 / 145.47 | 17.54 | 35.8 | 5534 | 3.12 |
| 10 ms | 10.55 / 21.07 / 31.45 | 21.97 | 34.0 | 5209 | 1.03 |
| 25 ms | 25.47 / 50.70 / 51.32 | 51.62 | 32.5 | 5056 | 0.52 |
| 50 ms | 50.52 / 51.93 / 100.75 | 51.99 | 34.7 | 5124 | 0.00 |
| 100 ms | 100.52 / 102.34 / 200.90 | 102.12 | 33.3 | 5412 | 0.00 |

Heartbeat through the local agent (64 B): p50 3.92 ms, p95 8.57 ms.

Comparison: at 1 ms polling, the sandbox adds ~1.5 ms to the small-message
p50 RTT (3.2 vs 1.7 ms), cuts pipelined throughput by ~40 % (19 vs 33 MiB/s)
and the small-message rate by ~7x (600-800 vs ~5000 msg/s): per-operation
cost of the mapped folder dominates, polling does not.

## Choice of defaults

- Agent and CLI readers: adaptive 1 to 20 ms. Idle cost is the 20 ms rate
  (~0.5 % of one core measured at 25 ms fixed), active latency is the 1 ms
  rate (p50 ~3 ms RTT).
- Fixed 1 ms polling costs ~4-5 % of one core per idle reader, for no
  throughput gain.

## Not measured / remaining manual tests

- `start --manual` (WindowsSandbox.exe + LogonCommand + power-off on
  shutdown): implemented, not exercised in this run.
- Interactive Ctrl-C on `exec` (exit 130): the cancellation path is covered
  by `tests/integration.rs::library_cancellation_kills_remote_process`
  (host-only), not by a keyboard test in the sandbox.
- Results on other machines, other Windows builds or other `wsb.exe`
  versions; repeated runs for variance.
- Long-running sessions near the 256 MiB default limit in the sandbox (the
  limit path is tested with 64 KiB files, see `scripts/robustness.ps1`).
- Desktop: transport limit of the desktop channel (same code path as the
  agent, not exercised), host lock/sleep while connected, multiple
  monitors, host display scaling, a desktop agent crash (not restarted),
  a real installer driven end to end.
