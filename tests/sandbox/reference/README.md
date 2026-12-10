# Reference outputs of the sandbox scripts

Full outputs of `acceptance.ps1`, `robustness.ps1` and `desktop.ps1`, run
in a real Windows Sandbox by [`run-reference.ps1`](../run-reference.ps1).
Each run goes in a folder named after its date. Each file starts with a
header: date, git commit, build id, host Windows version, shell, duration,
exit code and the count of PASS / FAIL lines. The user profile path is
replaced by `%USERPROFILE%`.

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
