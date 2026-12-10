# Spike: files created in a mapped folder while the sandbox runs

Issue #4. Question: when one side creates a file in a mapped folder after
the sandbox has started, when does the other side see it, and does it ever
see it incomplete? The answer shapes per-file screenshots (#5), `put_file`
(#8) and `get_file` (#9).

All numbers below were measured on one machine, on 2026-12-10. They are not
a guarantee for other machines or Windows builds.

## Setup

- Host: Windows 11 Pro 10.0.26300.10248, Windows Sandbox started by
  `wsb-toolkit start` (build `0.2.0-0098f096200059c0`), network disabled.
- h2g ("host to guest"): the host creates files in a folder mapped
  read-only with `--map-ro` (`C:\bridge\in\spkdata` in the guest).
- g2h ("guest to host"): the guest creates files under `C:\bridge\rx\spike`
  (the read-write mapping); the host reads the session `rx\` folder.
- Watchers poll in a tight loop: `FileInfo` (exists, length), then SHA-256
  of the whole file once the length is the expected one. Content is
  deterministic (seeded `System.Random`), so both sides know the expected
  hash. Folder watchers list the folder, then check every file.
- Times come from `GetSystemTimePreciseAsFileTime` on both sides. The guest
  clock offset is estimated over the `exec --stdin` channel (minimum of 40
  round trips), so every lag has an error of up to half that round trip,
  given with each run. Lags are counted from the end of the writer's last
  write (or rename). "ok" includes the time to hash the file.
- Scripts: [`tests/sandbox/spike-mapped-files.ps1`](../../tests/sandbox/spike-mapped-files.ps1)
  (visibility) and [`tests/sandbox/spike-mapped-rename.ps1`](../../tests/sandbox/spike-mapped-rename.ps1)
  (renames). Raw outputs: [`mapped-files/`](mapped-files/).

Runs kept (default parameters: 20 small files, 10 renames of 8 MiB, one
100 MiB file, a burst of 1000 files of 1 KiB):

| Run | What changed | Clock error |
|---|---|---|
| [A](mapped-files/run-a-baseline.txt) | baseline | ±3.6 ms |
| [B](mapped-files/run-b-guest-smb-cache-0.txt) | guest SMB client caches set to 0 (`Set-SmbClientConfiguration`) | ±17.6 ms |
| [C](mapped-files/run-c-notify-then-open.txt) | baseline + notify-then-open cases | ±18.8 ms |

## Results

### Host to guest

Lag in ms until the guest sees the file with the expected content
(min / p50 / max).

| Case | n | A | B | C |
|---|---|---|---|---|
| guest polls the name, host writes 4 KiB | 20 | 144 / 4996 / 5019 | 4969 / 4983 / 5064 | 91 / 4984 / 5000 |
| guest polls the name, host writes 8 MiB in a subfolder, then renames | 10 | 4986 / 5007 / 5033 | 4991 / 5008 / 5012 | 4982 / 4991 / 5003 |
| guest polls the name, host writes 100 MiB | 1 | 5232 | 5340 | 5305 |
| guest polls a new subfolder, host writes 1000 files of 1 KiB | 1 | 5311 (all verified) | 5153 | 5227 |
| host deletes a file the guest read, re-creates it with new content | 1 | 4992 | 4984 | 4992 |
| **notify-then-open**, 4 KiB | 20 | - | - | **15 / 27 / 35** |
| **notify-then-open**, 8 MiB | 10 | - | - | **13 / 45 / 49** |
| **notify-then-open**, 100 MiB | 1 | - | - | **352** |

In "notify-then-open", the host writes the file under a new name (temporary
name in a subfolder, then rename), then sends the name to the guest over
`exec --stdin`; the guest looks the name up for the first time. The lag
includes the message delivery.

Findings:

1. **A name the guest has looked up and not found stays "not found" for
   about 5 s.** When the guest polls for a file before it exists, it sees it
   about 5 s after the host created it (p50 4983-5008 ms in all runs). The
   only fast case of the polling series is the first run of run A and C,
   whose first lookup happened after the host write (one poll).
2. **Setting the guest SMB client caches to 0 changes nothing** (run B).
   Default values read in the guest: `FileNotFoundCacheLifetime` 5,
   `DirectoryCacheLifetime` 10, `FileInfoCacheLifetime` 10. The 5 s delay
   matches the first value, but `Set-SmbClientConfiguration` with 0 did not
   shorten it. Restarting the guest workstation service was not tried: it
   could break the mappings the transport uses.
3. **A name the guest has never looked up is visible at once**
   (notify-then-open: first lookup succeeds, 0 retries, p50 27 ms for 4 KiB
   including message delivery).
4. **No incomplete content was ever read on the guest side**: 0 full-size
   reads with the wrong hash, and no partial size seen, in every h2g case.
   With the 5 s delay the files were always complete when they appeared,
   so this does not prove a file being written cannot be seen partially.
   Writing under a temporary name and renaming avoids the question.
5. A file deleted and re-created under the same name was seen with its new
   content (after the same ~5 s).

### Guest to host

Lag in ms until the host sees the file with the expected content
(min / p50 / max).

| Case | n | A | B | C |
|---|---|---|---|---|
| guest writes 4 KiB | 20 | 1.8 / 2.1 / 13.2 | 16.1 / 17.2 / 30.1 | 11.6 / 13.0 / 22.4 |
| guest writes 8 MiB as `.tmp`, then renames | 10 | 11.7 / 12.0 / 12.7 | 25.7 / 26.3 / 31.1 | 22.1 / 25.0 / 39.2 |
| guest writes 100 MiB | 1 | 114 | 145 | 152 |
| guest writes 1000 files of 1 KiB in a new subfolder | 1 | all listed 1.4, all verified 316 | all listed 15.5, all verified 147 | all listed 12.7, all verified 145 |

Findings:

6. **Guest writes are visible on the host within milliseconds**, no 5 s
   delay in this direction. Differences between runs are within the clock
   error of each run.
7. **The host sees files while they are being written**: a growing size
   for the 100 MiB file (exists about 200-290 ms before the write ended),
   and size 0 then 4096 for most small files (19/20, 20/20, 20/20 runs).
   With a rename, the host never saw a partial size (0/10 in each run).
8. Guest renames in `C:\bridge\rx` worked on the first try (0/10 retried in
   each run).

### Renames on the host side of a read-only mapping

From `spike-mapped-rename.ps1` (one run, 2 s of retries per case):

| Case | Result |
|---|---|
| before start: rename in the folder to be mapped | ok |
| running: rename a new file in the mapped **root** | **fails**, `0x80070020` (sharing violation), for 15 s and more |
| running: rename a file created before start, in the root | **fails**, `0x80070020` |
| running: rename in a subfolder created after start | ok |
| running: move from an unmapped folder into the mapped **root** | **fails**, `0x80070020` |
| running: move from an unmapped folder into a mapped subfolder | ok |
| running: move a file out of the mapped root | ok |
| running: move a whole folder into the mapped root | **fails**, `0x80070020` |
| running: host rename in the session `rx\` root (read-write mapping) | ok |
| after stop: rename the file left in the root | ok |

Restart Manager reports no process holding the file when the rename fails.
Deleting a file in the root works. Writing new files in the root works.

9. **While the sandbox runs, nothing can be renamed or moved into the root
   of a read-only mapping**; inside a subfolder it works.

## Consequences for the design

- **Never let the guest poll for a file name before the file exists.** The
  host (or the guest) writes the complete file first, then announces its
  name over the transport; the other side opens it once. A name must never
  be reused or looked up before it is published: use unique names (id or
  random).
- **h2g publishing (`put_file`, #8):** write into a subfolder of the
  staging mapping (for example one subfolder per transfer), under a
  temporary name, rename inside that subfolder, then send the message.
  Do not rename or move into the mapping root.
- **g2h publishing (per-file screenshots #5, `get_file` #9):** the guest
  writes under a temporary name in `rx\`, renames, then sends the message;
  the host only opens names it was told about and checks size and hash.
  The host must never treat a file it sees in `rx\` as complete on its own.
- Expected cost per published file, from these runs: tens of ms for small
  files, about 350 ms for 100 MiB including hashing.

## Not covered

- Other Windows builds, other machines, a host under load.
- Files larger than 100 MiB, many concurrent writers.
- Whether the 5 s guest negative cache can be disabled some other way.
- Directory listing freshness beyond the burst case (listings are not
  needed if names are announced).
