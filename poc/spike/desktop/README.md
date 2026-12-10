# Spike: screen capture and input inside Windows Sandbox

> Implemented since: `start --desktop` and the `desktop` commands (see the
> main README and docs/architecture.md). This page keeps the spike findings.

Question: can a process inside the sandbox capture the screen and drive the
mouse and keyboard, as a basis for "computer use" tools in a future MCP
toolkit? Measured on 2026-12-03, same machine as the rest of the POC
(Windows 11 10.0.26200, `wsb.exe` 0.8.114.0). Raw logs and downscaled
screenshots are in [results/](results/).

Probe: [desktop.ps1](desktop.ps1) (PowerShell + .NET `CopyFromScreen`, Win32
`SendInput`), mapped with `start --map-ro`, launched either by the bridge
agent (SYSTEM) or with `wsb exec --run-as ExistingLogin` in the user session.

## Results

| Context | Input desktop | Screenshot | SendInput / click |
|---|---|---|---|
| Bridge agent (SYSTEM, session 0), headless `wsb start` | none (error 1) | fails ("invalid handle") | refused (error 5) |
| User session after `wsb connect`, window visible | `Default` | OK, 2736x1111, 60-110 ms | OK: text typed in a console (accents included), click opened the Start menu |
| Same, client window **minimized** | `Default` | OK, desktop still rendered | OK |
| Same, client window **hidden** (`ShowWindow(SW_HIDE)`, not in taskbar) | `Default` | OK | OK (Start menu opened) |
| Client window **closed** (session disconnected) | none (error 5) | fails | refused (error 5) |
| After closing, `tscon 1 /dest:console` | - | there is no console session in the sandbox | - |
| Reconnect with `wsb connect` (started minimized) | session active again after 3.6 s | OK | OK; previous windows and typed text still there |
| `Start-Process -Verb RunAs` | stays `Default` | OK | no prompt |

Other facts:

- `wsb connect` creates the user session (`WDAGUtilityAccount`, session 1)
  in ~6 s on first connect. After that, `wsb exec --run-as ExistingLogin`
  works (it failed before with 0x80070520) and returns in ~3 s for a short
  command, or when the process ends.
- **UAC is disabled** in the sandbox (`EnableLUA=0`): user-session
  processes run at **High** integrity, elevation never prompts, no secure
  desktop. UIPI is therefore not an obstacle for installers.
- Closing the client window only disconnects: the sandbox keeps running and
  `wsb stop` / `wsb-bridge stop` still work (the client process exits with it).
- The session resolution was the host window/screen size at first connect
  (2736x1111 here; with the implementation, a reconnection later gave
  2752x1120). Resizing the client window later did not change it, and
  `wsb connect` has no resolution option. Screenshots must be downscaled by
  the agent (and click coordinates scaled back).
- Full-resolution PNG screenshots are large (5.7-8.9 MB with the default
  photo wallpaper). A downscaled 1280-px JPEG is 0.2-0.3 MB.
- A window started from the probe did not always get the focus (Windows
  foreground lock): text went to the previously focused console. Tools must
  activate windows explicitly or click before typing.
- `notepad.exe` does not exist in the sandbox image.

## Conclusions for the toolkit

Feasible, with this design:

1. Keep the existing SYSTEM agent for `exec` (session 0, no desktop needed).
2. Add a **desktop agent** in the user session:
   `wsb connect` started minimized, window hidden once the session is
   active, then `wsb exec --run-as ExistingLogin` to start
   `wsb-bridge desktop-agent` (same exe). It can share the transport (own
   stream ids) or get its own file pair.
3. Desktop protocol messages: Screenshot request/response (downscaled,
   compressed), MouseMove/Click/Drag/Scroll, KeyText (Unicode), KeyCombo,
   ActivateWindow, ListWindows.
4. Screenshot encoding: WIC (JPEG/PNG) through COM, or a small built-in PNG
   encoder; downscale to ~1280 px first. With ~0.3 MB per image, the 256 MiB
   transport limit allows ~800 screenshots: segment rotation (or one file per
   screenshot in `rx\`) becomes necessary for long sessions.
5. Never close the client window: a disconnected session has no desktop.
   If it happens, the host re-runs `wsb connect` (3.6 s) and hides it again.

Open points (not tested): behaviour when the host locks or sleeps, multiple
monitors, the effect of host display scaling on the session resolution,
UI Automation (accessibility tree) as a complement to pixels, and whether
hiding the client window survives host session lock/unlock.
