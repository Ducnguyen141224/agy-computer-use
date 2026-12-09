# Porting Notes: `agy-computer-use` (Node.js + C# .NET 10 + C) -> Pure Rust (`v1.3.0`)

## 1. End State & Architecture
- **End State**: **A. Whole-App Pure-Rust Replacement** (`agy-computer-use.exe` + `agy_desktop.dll`), retaining 100% wire/behavioral compatibility with Antigravity MCP (`tools/list`, `resources/list`, `tools/call`), the unpacked Chrome MV3 Extension (`extension/background.js` `com.antigravity.computer_use`), `agy-desktop` CLI subcommands, and `ffi/agy_desktop.h` C ABI consumers.
- **Zero External Runtime Dependencies**: Replaces Node.js 22 (`@modelcontextprotocol/sdk`, `playwright-core`, QuickJS/WASM worker), .NET 10 (`AgyComputerUse.exe`), and Zig-compiled `agy_desktop.c` with a single unified Cargo workspace targeting `x86_64-pc-windows-gnullvm` (`windows` v0.58 + QuickJS-NG C11).

## 2. Source-to-Rust Module Correspondence

| Legacy Source (`v1.2.x`) | Pure-Rust Target (`v1.3.0`) |
| --- | --- |
| `src/tools.mjs`, `src/browser-tools.mjs`, `src/guides.mjs`, `src/som-png.mjs`, `src/task-context.mjs` | `crates/agy-protocol` (`tools.rs`, `browser_tools.rs`, `guides.rs`, `som_png.rs`, `task_context.rs`, `error.rs`, `traits.rs`, `text_fold.rs`) |
| `native/DesktopService*.cs` (UIA3, Filters, Input, Query, Read, Selection, Session, Shell, SurfaceTree, System, Validation, WaitText, Events, Lease, Notifications), `UiaElement.cs`, `StaDispatcher.cs`, `Native*.cs` | `crates/agy-win-core` (`WinCoreService` on dedicated STA COM thread with `CUIAutomation8`) |
| `native/WindowCapture.cs`, `DesktopService.DisplayCapture.cs`, `DesktopService.Som.cs`, `LocalOcr.cs`, `ControlPresentation.cs`, `PointerPresenter.cs`, `BannerPresenter.cs`, `HighlightPresenter.cs`, `CursorOverlay.cs`, `LayeredSurface.cs`, `ControlScope.cs` | `crates/agy-win-vision` (`VisionEngine` implementing `VisionHooks`: D3D11 + WGC, `Windows.Media.Ocr`, Hybrid SoM, `WH_KEYBOARD_LL`/`WH_MOUSE_LL` hooks, 180–240Hz `UpdateLayeredWindow` Dual Cursor overlays) |
| `src/browser-controller.mjs`, `src/extension-hub.mjs`, `src/native-host.mjs` | `crates/agy-browser` (`BrowserController` Direct CDP 1.3 over WebSocket, `ExtensionRelayHub`, `run_native_host_stdio`) |
| `src/workflow-runtime.mjs`, `src/runtime-worker.mjs` | `crates/agy-quickjs` (`WorkflowRuntime` + `WorkflowPool` over embedded QuickJS-NG C11 with 32 MiB heap cap, interrupt deadline, and stateful `bindApp`/`openTab`/`bindTab`) |
| `src/server.mjs`, `src/desktop-controller.mjs`, `src/cli.mjs`, `src/ipc-client.mjs`, `native/Program.cs`, `native/Program.Pipe.cs` | `crates/agy-server` (`agy-computer-use.exe`: MCP stdio server, `DesktopController`, Named Pipe `--daemon`/`--pipe-client`, `--extension-hub`, `--native-host`, CLI subcommands) |
| `ffi/agy_desktop.h`, `ffi/agy_desktop.c` | `crates/agy-ffi` (`cdylib` `agy_desktop.dll` exporting `agy_init`, `agy_client_create`, `agy_call`, `agy_free`, `agy_client_destroy`) |
| `scripts/build-plugin.mjs`, `setup.ps1`, `caidatnhanh.bat`, `cai-extension-chrome.bat` | `scripts/build-plugin.ps1`, `setup.ps1`, `caidatnhanh.bat`, `cai-extension-chrome.bat` |

## 3. Subtle Behavioral Quirks Preserved Intact
- **MCP `CallToolResult` Error & Image Stripping**: `verification == "failed"`, any failed batch entry, or `not_started > 0` sets `isError: true`; `image` base64 PNG strings are stripped into `image_index` and emitted once as `{ type: "image", mimeType: "image/png" }`, while `result` and `emitted` from guest QuickJS cannot forge native image content blocks.
- **UTF-16 vs Scalar String Bounds & JS `Math.round`**: JSON Schema `minLength`/`maxLength`, QuickJS 16,000-char return cap, and `TaskContext.compact` measure UTF-16 code units; `type_text` `interval_ms` delay counts Unicode scalar values (`[...text].length`); `som_png` coordinate rounding matches JS `Math.round` (`(x + 0.5).floor()`).
- **COM MTA Process Keepalive**: `CoIncrementMTAUsage` is pinned once via `OnceLock` so WinRT `Windows.Media.Ocr` and `Windows.Graphics.Capture` activation factories never dangle across short-lived worker thread exits.
- **Safety Latch (`USER_STOPPED`)**: Pressing `ESC` or clicking a physical non-injected mouse button during active desktop control latches `USER_STOPPED`, permitting read-only recovery inspections while rejecting mutations until a direct `desktop_system { operation: "control_resume" }` call.
- **QuickJS Failure Latch**: Any failed tool call or failed postcondition latches `WORKFLOW_HALTED` and resets the session runtime even if guest JS wraps the call in `try { ... } catch {}`.
- **Non-Destructive Clipboard & Tab Isolation**: Desktop `paste` snapshots clipboard formats and restores them only if `GetClipboardSequenceNumber()` matches; browser `paste` uses virtual `ClipboardEvent` without touching the OS clipboard; `browser_session end` closes temporary work tabs while detaching cleanly from `mark_deliverable` and fail-closed `claim_tab` user tabs.
