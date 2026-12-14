# Reference outputs of the sandbox scripts

Full outputs of the scripts of `tests/sandbox/`, run in a real Windows
Sandbox by [`run-reference.ps1`](../run-reference.ps1) (under PowerShell 7;
the scripts themselves run under Windows PowerShell 5.1). Each run goes in
a folder named after its date. Each file starts with a header: date, git
commit, build id, host Windows version, shell, duration, exit code and the
count of PASS / FAIL lines. The user profile path is replaced by
`%USERPROFILE%`.

These are measurements on one machine, kept to compare later phases
against. They are not a guarantee for other machines.

| Date | Build | acceptance | robustness | desktop |
|---|---|---|---|---|
| [2026-12-10](2026-12-10/) | `0.2.0-0098f096200059c0` | 15 PASS, 0 FAIL | 6 PASS, 0 FAIL | 24 PASS, 0 FAIL, 1 INFO line |

Notes on the 2026-12-10 run:

- The header says "working tree has changes": `run-reference.ps1` itself
  was not committed yet when it ran. The build was made from commit
  `3d21bd8` with no change to the crates.
- `desktop.ps1` prints 24 checks (PASS/FAIL) and one INFO line
  (`type --stdin`), which is not a check. The 2026-12-04 result written as
  "25/25" in `docs/toolkit.md` probably counted that line too; its output
  was not kept.
- The host header line was corrected by hand from "Windows 10 Pro" to
  "Windows 11 Pro": the registry `ProductName` still says "Windows 10" on
  build 26300. `run-reference.ps1` now does this itself.

## 2026-12-14: scenarios of issue #10 (gap 12)

[2026-12-14](2026-12-14/), build `0.2.0-aad066fa24cacb5d`, commit
`373bf72`, run with `-Include desktop-limit,display`. Host: Windows 11 Pro
26H2 build 26300, two monitors (3440x1440 primary and 1920x1200), both at
100 %.

| Script | Result |
|---|---|
| acceptance | 15 PASS, 0 FAIL |
| robustness | 2 PASS, 0 FAIL, then stopped: see below |
| desktop | 26 PASS, 0 FAIL |
| put | 21 PASS, 0 FAIL |
| get | 29 PASS, 0 FAIL |
| rotation | 11 PASS, 0 FAIL |
| desktop-limit | 13 PASS, 0 FAIL (650 s) |
| display | 10 PASS, 0 FAIL |

What was measured:

- **Desktop transport limit, before per-file screenshots (#5).** With a
  16 MiB desktop transport, the POC build stops after 8 PNG screenshots
  (16,485,952 bytes): "guest-to-host transport limit reached", the desktop
  agent stops and no longer answers; `exec` still works.
- **After (#5, #6).** 17 PNG screenshots (35 MB, twice the file size) go
  through the same session, `rx\shots` is left empty. A desktop request
  writes 20-24 B host to guest and 38-162 B guest to host (`info` 162 B,
  screenshot 116 B, `windows` 38 B), about 50-125 ms per call with one
  client: half a 16 MiB file, where the desktop transport moves to its next
  segment, takes about 52,000 `info` requests (0.8 h at one client). With
  8 clients at once, the transport moved to segment 1 after 47,569
  requests in 568 s, with no failed request; screenshot, `windows` and
  `status` work after it. With the default 1 GiB file, the same rotation
  would need about 3.3 million `info` requests.
- **Multiple monitors and scaling at 100 %.** The Windows Sandbox window
  (2752x1152 on the primary monitor) gives a sandbox display mode of
  2736x1111 at 96 DPI; the desktop agent reports the same screen size;
  screenshots have the logical size (1280x520); the cursor lands where it
  is moved (centre, last pixel, origin); a point just outside is refused.

Notes on the 2026-12-14 run:

- `robustness.ps1` stopped on its third session: the sandbox started, but
  its agent did not answer within 120 s ("agent did not answer within
  120s"), and the script throws on a failed start. Run again alone right
  after on the same build: 6 PASS, 0 FAIL. The same start failure was seen
  once in `put.ps1` in an earlier run of the day (passed on the next run):
  about 2 starts out of 40 that day. The cause is not known.
- `desktop.log` is capped at 1 MiB and each desktop request adds a line:
  after tens of thousands of requests the line of the rotation is dropped.
  `desktop-limit.ps1` sees the rotation from the `desktop.N.bin` files.
- Not measured in this run, because they need a person at the host:
  host lock and sleep (`host-power.ps1`), display scaling other than
  100 % and the window moved to the other monitor (`display.ps1 -Passes
  3`), and a session of several hours (`long-session.ps1`). A short run of
  `long-session.ps1` is described below.

Short runs of the other two scripts on the same day (outputs not kept,
the session folder size counts the pre-allocated transport files):

- `long-session.ps1 -Hours 0.1 -ActiveMinutes 2 -IdleMinutes 2`: 4
  samples, 180 operations, none failed; exec 109-307 ms, screenshot
  101-298 ms (the first sample is the slowest); the two agents grew from
  16.5 to 29.3 MB of working set, handles stayed at 229; the session
  folder grew by 45 MB (logs and segments). A run of several hours is
  still to be done.
- `host-power.ps1 -NonInteractive`: probes before any power change pass;
  lock and sleep are skipped, as expected without a person at the host.
