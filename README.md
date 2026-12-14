# WSB-Execution-AI

Let an AI agent carry out, inside a disposable **Windows Sandbox**, any
operation that should not run on the real machine: scripts, command-line
tools, configuration and registry changes, installers, experiments on a
clean Windows. The agent runs the operation, drives any UI, checks the
result and reports back; the host stays untouched. The host drives the
sandbox through a file-based transport over mapped folders (no network).

Not for malware analysis: the toolkit does not add isolation, Windows
Sandbox is the only boundary (see [poc/docs/security.md](poc/docs/security.md)).

## Layout

| Folder | Content | Status |
|---|---|---|
| [`poc/`](poc/README.md) | Proof of concept: the `wsb-bridge` crate (bridge core, host CLI, SYSTEM and desktop agents in one exe), tests, sandbox scripts, spikes, design docs | **frozen** reference, measured on one machine |
| `core/` | `wsb-core` crate: protocol, transport, host session, diagnostics, shared argument parser, build id (rlib; later also `wsb_core.dll`) | copied from the POC and split |
| `agent/` | `wsb-agent.exe`: static guest agent copied into each sandbox (SYSTEM agent, desktop agent, diagnostics guest ends) | copied from the POC and split |
| [`tools/`](tools/README.md) | `wsb-toolkit/` crate (host CLI `wsb-toolkit.exe`), build script; later PowerShell / Python / JS modules | CLI and build script |
| [`mcp/`](mcp/README.md) | `wsb-mcp.exe`: MCP server that exposes the core to an AI client | to be built |
| [`skills/`](skills/README.md) | Skill(s) that teach the agent the workflow and the traps | to be written |
| `tests/sandbox/` | Real Windows Sandbox scenarios (acceptance, robustness, desktop), copied from `poc/scripts/` | passing |
| [`docs/`](docs/toolkit.md) | Toolkit-level documents: production plan ([French](docs/toolkit.fr.md)), [disk guard](docs/disk-guard.md), spikes | |

The root `Cargo.toml` is a workspace (`core`, `agent`, `tools/wsb-toolkit`);
`poc/` is excluded and builds on its own. All executables link the core
statically and use the static CRT (`.cargo/config.toml`). The host copies
`wsb-agent.exe` from its own directory into each session and refuses an
agent built from other sources (build id checked in the handshake). Script
modules will first call `wsb-toolkit.exe --json`, and may load
`wsb_core.dll` later; see [docs/toolkit.md](docs/toolkit.md) section 3.

## Quick start (without MCP)

```powershell
.\tools\build.ps1                          # fmt, clippy, release build, copies both exe to tools\bin
.\tools\bin\wsb-toolkit.exe start
.\tools\bin\wsb-toolkit.exe exec whoami
.\tools\bin\wsb-toolkit.exe stop
```

`wsb-toolkit.exe` and `wsb-agent.exe` must stay in the same folder. The
commands are those of the POC (`start`, `status`, `exec`, `desktop ...`,
`benchmark`, `diag fs`, `stop`): see [poc/README.md](poc/README.md) for
requirements, commands and limits, and `wsb-toolkit help`.

`start` refuses to run with less than 10 GiB free on the volume of the
bridge home, and a guard process stops the session if free space drops
below that or if the sandbox writes more than 4 GiB to its `rx\` folder
(`--min-free-space`, `--max-session-bytes`): see
[docs/disk-guard.md](docs/disk-guard.md).

## Build and test

```powershell
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace                     # builds wsb-agent.exe too, needed by the host tests
.\tests\sandbox\acceptance.ps1             # real sandbox, release build
.\tests\sandbox\robustness.ps1
.\tests\sandbox\desktop.ps1
```

## License

MIT, see [LICENSE](LICENSE).
