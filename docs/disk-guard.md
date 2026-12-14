# Disk guard

The sandbox can write to the host through one read-write mapping, the
session `rx\` folder. Without a limit, a misbehaving or compromised sandbox
can fill the host volume. The transport size limits (`--max-file-size`,
`--desktop-max-file-size`) only stop the host *reader*: any process in the
sandbox can still create other files in `C:\bridge\rx`, in sub-folders or
in alternate data streams. The disk guard bounds that risk (gap 2 in
[toolkit.md](toolkit.md), issue #7).

It does **not** make the file system enforce a quota, and it does not
strengthen the isolation of Windows Sandbox.

## Limits

| Option of `start` | Default | Effect |
|---|---|---|
| `--min-free-space BYTES` | 10737418240 (10 GiB) | `start` refuses to create a session when the volume holding the bridge home has less free space; during the session, the session is stopped when free space drops below it |
| `--max-session-bytes BYTES` | 4294967296 (4 GiB) | the session is stopped when the data under its `rx\` folder exceeds it |
| `--guard-interval-ms N` | 1000 | interval between two checks (50 to 60000) |

`--max-session-bytes` must be at least the transport limits plus 80 MiB
(`--max-file-size`, plus `--desktop-max-file-size` with `--desktop`): the
transport files may legitimately grow to their limit, and the margin covers
the logs (16 MiB) and one screenshot file of the largest accepted size
(64 MiB) waiting in `rx\shots\` for the host to read and remove it.
`start` refuses a smaller cap.

Since segment rotation (issue #6), the transport limits apply to one
segment file each, not to the session: the agent asks for the next segment
when its guest-to-host file is half full, and the files of the segment it
left are deleted as soon as no running client reads them. `rx\` then holds
the current segment and, for a short time, the one just left (deleted when
a client reads past its last frame). A long session no longer ends at the
transport limit, so the cap above is what bounds the data the sandbox can
leave in `rx\` at one time, not the total it can send.

Free space is the space available to the current user
(`GetDiskFreeSpaceExW`), so NTFS quotas of the user are included.

## How it works

The toolkit has no host daemon: each command is a separate process. Once
the agent has answered, `start` launches a detached guard process
(`wsb-toolkit.exe guard ...`, internal command) that lives as long as the
session. No guard, no session: if the guard cannot be started, `start`
fails and cleans up.

Every interval, the guard:

1. reads the session state; it exits when the session is stopped or
   replaced. A state it cannot read (for example a file briefly locked by
   another program) is read again at the next interval: it never ends the
   guard, and the guard never stops a session it could not confirm;
2. checks the free space of the volume holding the bridge home;
3. measures the data under the session `rx\` folder.

On the first violation it writes the reason to `<home>\guard-stop.txt` and
stops the session like `stop` does: a `wsb.exe` session is stopped at once
(`wsb stop`), the other modes ask the agent to exit (manual mode: the
agent powers the sandbox off). Then the session files are removed. The
guard only removes them once the stop is confirmed: the sandbox is no
longer listed by `wsb.exe`, the local agent exited, or, in manual mode,
the agent acknowledged the power-off. A manual sandbox whose agent does not
answer cannot be stopped by the guard: close the Windows Sandbox window,
then run `wsb-toolkit stop`. If the stop fails or is not confirmed (for
example `wsb.exe` errors), the session stays active: the
guard keeps retrying, with pauses growing from 1 s to at most 30 s, until
the session is stopped (by the guard or by someone else), and appends each
failure to `guard-stop.txt`. The next CLI command that needs a session
prints the reason:

```text
wsb-toolkit: no active session; run `wsb-toolkit start` (last session ... stopped
by the disk guard (unix time ...): the sandbox wrote 400.0 MiB under ...\rx
(cap 272.0 MiB, --max-session-bytes))
```

`status` shows the guard and both measures, and reports a failure (exit 1)
when the guard is not running or a limit is crossed:

```text
disk guard: pid 28580 (running), free space 43.6 GiB (min 10.0 GiB), session 98.1 KiB of 4.0 GiB
```

`start`, `stop` and each stop attempt of the guard hold a lifecycle lock
shared by every process using the same bridge home (named mutex
`Local\wsb-toolkit-lifecycle-<hash of the home path>`), and the guard
checks under that lock that the session is still the one it watches. A
teardown also removes the session state only while it still describes the
session being stopped, so a late stop never deletes the state of a newer
session. `start` and `stop` say so when they wait for the lock (at most
15 minutes).

A new `start` deletes `guard-stop.txt`. One guard at most runs per session
(named mutex `Local\wsb-toolkit-guard-<session folder>`).

## Measuring a hostile folder

`rx\` is written by the sandbox, so the scan treats it as hostile:

- links, junctions and other reparse points are counted as entries but
  never followed or measured; a reparse point as the `rx\` folder itself is
  a violation;
- the scan is bounded: more than 100000 entries or more than 32 levels of
  sub-folders is itself a violation (the session is stopped rather than
  scanned forever);
- every data stream is counted, alternate data streams of files and of
  folders included (`FindFirstStreamW`); a plain directory listing would
  miss them;
- logical sizes are counted: a sparse file counts in full, which errs on
  the safe side;
- only a file system that cannot list streams falls back to the plain file
  size; any other failure to list the streams of an item (access denied,
  I/O error) fails the measure, which stops the session;
- the guard only reads metadata. It never opens file contents and never
  deletes anything itself: it stops the session through the same cleanup
  as `stop`, which removes `rx\` with its sub-folders only once the
  sandbox is stopped, never follows links, uses the same bounds as the
  scan, and moves what it cannot remove to `quarantine\` (see section 7 of
  [toolkit.md](toolkit.md)). The quarantine path is then added to
  `guard-stop.txt`.

Residual race: between the moment the scan sees a real sub-folder and the
moment it lists it, the sandbox can replace it with a junction. The scan
then lists the junction target, a host folder. It only reads metadata
there, within the same entry bound; nothing is written or deleted.

## Measured behaviour

Real Windows Sandbox, release build, 2026-12-10 (host Windows 11 build
26300, bridge home on an SSD):

- `start --min-free-space 18446744073709551615`: refused before any
  sandbox or session folder was created, exit 1.
- Alternate data streams written by the guest (`Set-Content -Stream`) are
  visible from the host through the mapping with their size; `status`
  counted them.
- Growth of a file the guest keeps open is visible from the host every
  second (about 30 MB/s observed with 1 MiB writes and 20 ms pauses), with
  and without `Flush($true)` in the guest.
- Cap test, `--max-session-bytes 285212672` (272 MiB), guard interval
  2 s (the default at the time): the guest wrote 400 MiB in one burst and
  its `exec` finished (exit 0, about 10 s) before the session was stopped;
  the guard recorded 400.0 MiB; the session state was gone about 15 s after
  the `exec` started; no sandbox, session folder or guard process was left.

So the cap is enforced **with a delay**: the overshoot is about the
sandbox write throughput multiplied by the check interval plus the time to
stop the sandbox (several seconds). The free-space threshold is the
margin that absorbs it; keep it well above what the sandbox can write in
that time.

## Limits of the guard

- It runs as a separate process of the current user. If it is killed,
  nothing guards the session; `status` then reports `NOT RUNNING`.
- Other writers on the same volume (other programs, other sandboxes,
  Windows Sandbox's own disk) also consume free space; the guard only
  stops the bridge session.
- Writes inside the sandbox's own virtual disk are not measured: they are
  bounded by Windows Sandbox, not by this tool.
- The quarantine folder of the bridge home is not watched and never
  emptied automatically: what the cleanup moved there still uses disk
  space until the user deletes it.

## Hard limit: fixed-size volume (optional)

For a limit the file system enforces, put the bridge home on a dedicated
fixed-size volume, for example a VHDX (not tested with Windows Sandbox
yet):

```powershell
# Administrator PowerShell, Hyper-V module
New-VHD -Path D:\wsb-home.vhdx -SizeBytes 40GB -Fixed |
  Mount-VHD -Passthru | Initialize-Disk -PassThru |
  New-Partition -AssignDriveLetter -UseMaximumSize |
  Format-Volume -FileSystem NTFS -NewFileSystemLabel wsb-home
$env:WSB_BRIDGE_HOME = 'W:\wsb-bridge'   # the drive letter assigned above
```

The sandbox can then fill at most that volume. Keep the guard on: it stops
the session before the volume is full. NTFS quotas for a dedicated account
are another option, also not tested.
