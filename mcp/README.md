# mcp — `wsb-mcp` server (to be built)

MCP server (stdio, JSON-RPC) that lets an AI client (Claude Code, Claude
Desktop, other MCP hosts) drive one Windows Sandbox through the bridge.

Nothing is implemented yet. The design is in
[docs/toolkit.md](../docs/toolkit.md), sections 3, 4 and 7. Key points:

- A Rust crate here (`mcp/wsb-mcp/`) that links the core crate
  (`wsb-core`, in `core/`) statically, not its DLL and not the CLI. The
  result is a single static `wsb-mcp.exe`.
- `serde`/`serde_json` allowed in this crate only; the bridge core stays
  `windows-sys` only. No async runtime.
- One sandbox per server, started on demand, stopped on `sandbox_stop`,
  client disconnect or idle timeout.
- Tools: `sandbox_start`, `sandbox_status`, `sandbox_stop`, `exec`,
  `screenshot`, `click`, `move`, `drag`, `scroll`, `type_text`, `key`,
  `list_windows`, `activate_window`, `desktop_reconnect`, `put_file`,
  `get_file`, `wait`.
- Policy file edited by the user only: folders allowed for mapping,
  quarantine folder, limits. Paths outside it are refused whatever the model
  asks. Sandbox content in results is marked as untrusted.

Planned layout:

```
mcp/
  wsb-mcp/
    Cargo.toml
    src/
    tests/            JSON-RPC round trips against a --local session
  config.example.toml
```

The Cargo workspace at the repository root (`core`, `agent`,
`tools/wsb-toolkit`) already shares one `target/`, one `Cargo.lock` and the
static CRT setting (`.cargo/config.toml`); `mcp/wsb-mcp` will be added to
its members. The build id (`wsb_core::BUILD_ID`) hashes the sources of the
core, agent and CLI: add `../mcp/wsb-mcp/src` to `core/build.rs` so the
server and its agent are checked the same way.
