# AGY Computer Use — Pure-Rust System Architecture

## 1. Unified Binary & Zero-Dependency Runtime

- **Single Native Runtime (`agy-computer-use.exe` + `agy_desktop.dll` + `AGY-Computer-Use-Setup-x64.exe`)**: Compiled natively for `x86_64-pc-windows-gnullvm` with zero external runtime dependencies (no Node.js, no `.NET Runtime`, no Playwright).
- **Interfaces**:
  - **Antigravity MCP Server** (`tools/list`, `resources/list`, `tools/call` over stdio) exposing 20 strictly validated desktop and browser tools plus 11 on-demand topic guides (`agy://guides/*`).
  - **Chrome MV3 Extension Bridge (`com.antigravity.computer_use`)**: Zero-prompt attachment to the user's running Chrome via `ExtensionRelayHub` (`--extension-hub-daemon`) and Chrome Native Messaging (`--native-host`), isolating agent work inside the **`Antigravity`** Tab Group.
  - **Named Pipe Daemon & C ABI (`ffi/agy_desktop.h`)**: Same-user ACL-protected Named Pipe server (`--daemon`) paired with `agy_desktop.dll` (`agy_init`, `agy_client_create`, `agy_call`, `agy_free`, `agy_client_destroy`).
  - **1-Click Win32 GUI Setup & Silent Background Auto-Updater**: Per-Monitor DPI V2 native installer (`crates/agy-installer`) with SHA-256 verified embedded payload and WinHTTP TLS background updates (`crates/agy-server/src/updater.rs`).

## 2. Workspace Crate Boundaries

| Crate | Responsibility |
| --- | --- |
| `crates/agy-protocol` | 20 MCP tool schemas, strict contract validator `validate_call`, 11 `agy://guides/*` resources, pure-Rust Set-of-Marks PNG renderer (`som_png.rs`), `TaskContext`, and `VisionHooks` / `HostBridge` traits. |
| `crates/agy-win-core` | Dedicated STA COM `CUIAutomation8` accessibility engine, DWM window snapping/management, keyboard/mouse synthesis, sequence-guarded non-destructive Clipboard (`CF_UNICODETEXT` + `CF_HTML`), and WinRT Notifications. |
| `crates/agy-win-vision` | Direct3D11 + `Windows.Graphics.Capture` in-RAM capture, WinRT `Windows.Media.Ocr`, Hybrid UIA+OCR Set-of-Marks, low-level `WH_KEYBOARD_LL` / `WH_MOUSE_LL` safety hooks, and 180–240Hz `UpdateLayeredWindow` premultiplied BGRA32 overlays (`WDA_EXCLUDEFROMCAPTURE`). |
| `crates/agy-browser` | Direct CDP 1.3 WebSocket `BrowserController`, local `ExtensionRelayHub` daemon, and Chrome Native Messaging host with Z-order occlusion awareness and instant background scrolling. |
| `crates/agy-quickjs` | Sandboxed QuickJS-NG C11 workflow VM (`32 MiB` heap cap, wall-clock interrupt deadlines, cancel-safe `sleep(ms)`, and stateful `desktop.bindApp` / `browser.openTab` / `browser.bindTab` handles). |
| `crates/agy-server` | Unified `agy-computer-use.exe` entrypoint: MCP stdio server, `DesktopController`, Named Pipe daemon, Extension Hub, Native Host, WinHTTP self-updater, and CLI subcommands. |
| `crates/agy-ffi` | `cdylib` C ABI client (`agy_desktop.dll`) communicating over authenticated same-user Named Pipes. |
| `crates/agy-installer` | Native Win32 GUI installer & updater (`AGY-Computer-Use-Setup-x64.exe`). |

## 3. Core Safety & Correctness Invariants

- **MCP `CallToolResult` Integrity & Anti-Forgery**: Failed postconditions (`verification == "failed"`) or batch failures map strictly to `isError: true`. Raw capture PNG bytes live exclusively in host `CaptureStore` / `artifacts` and are emitted once as `{ type: "image", mimeType: "image/png" }` — guest QuickJS return values and `emit()` payloads cannot forge MCP image blocks.
- **COM MTA Process Keepalive**: `CoIncrementMTAUsage` is pinned once per process via `OnceLock` so WinRT `Windows.Media.Ocr` and `Windows.Graphics.Capture` factories remain valid across worker thread lifecycles.
- **Immediate User Takeover (`USER_STOPPED`)**: Pressing `ESC` (both desktop and browser modes) or clicking a physical non-injected mouse button during active desktop control immediately latches `USER_STOPPED`, halting mutations until a new explicit user instruction.
- **Dual-Mode Visual Isolation**: Desktop mode displays the continuous `#31A8FF` screen frame and drives the OS cursor smoothly at 180–240Hz; Browser mode suppresses screen borders and renders a tab-scoped virtual cursor verified against `chrome.exe`/`msedge.exe` process identity, window title, and live Win32 Z-order occlusion.
- **QuickJS Failure Latch & Zero-Disk Privacy**: Any failed tool call or postcondition latches `WORKFLOW_HALTED` and resets the session runtime even if guest JS wraps the call in `try { ... } catch {}`. All captures, observations, and snapshots reside strictly in RAM.
