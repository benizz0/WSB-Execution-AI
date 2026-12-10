# tools — CLI, script modules and build

Everything needed to use the skill, or the bridge directly without MCP.
Design: [docs/toolkit.md](../docs/toolkit.md), section 3.

| Path | Role | Status |
|---|---|---|
| `wsb-toolkit\` | Crate of the host CLI `wsb-toolkit.exe` (links `wsb-core` statically) | available, text output |
| `build.ps1` | fmt, clippy, release build of the workspace; copies `wsb-toolkit.exe` and `wsb-agent.exe` to `tools\bin\` | available |
| `bin\` | Built binaries (not versioned, see `.gitignore`) | `wsb-toolkit.exe`, `wsb-agent.exe` |
| `powershell\WsbToolkit.psm1` + `.psd1` | PowerShell module (5.1 and 7) | to be written |
| `python\wsb_toolkit\` (`__init__.py` + `.pyi`) | Python package | to be written |
| `js\wsb-toolkit.js` (JSDoc) + `index.d.ts` | JavaScript module | to be written, runtime to choose |

`wsb-toolkit.exe` and `wsb-agent.exe` must stay together: the host copies
the agent from its own directory into each session, and refuses an agent
whose build id differs from its own.

The three modules will expose the same functions with the same names
(start, status, stop, exec, screenshot, click, type, key, windows...).

- **Stage 1:** each function starts `wsb-toolkit.exe ... --json` and parses
  its output. No native dependency. Needs `--json` first (gap 11).
- **Stage 2 (only if needed):** the same functions load `wsb_core.dll`
  through its C ABI. Callers do not change.

```powershell
.\tools\build.ps1
.\tools\bin\wsb-toolkit.exe help
```

Sandbox scenarios live in `tests/sandbox/`: they check the toolkit itself.
Code placed here is for using it.

Security:

- Modules start the exe, or load the DLL, by absolute path next to the
  module, never through `PATH` or the DLL search order.
- Binaries in `bin\` run on the host. Never put a file brought back from
  the sandbox here, and never run anything from the sandbox's `rx` folders.
