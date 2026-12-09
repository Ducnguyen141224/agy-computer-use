# `agy-win-core` — C# to Pure-Rust Porting & Architecture Guide

`agy-win-core` is the 100% pure-Rust Windows UIA3 Accessibility (`CUIAutomation8`), Window/Shell Management, DWM Geometry, Physical/Background Input, Non-Destructive Clipboard, and Notification engine for `computer-use-agy-rs`.

## 1. Public API (`agy_win_core`)

### Primary Engine (`WinCoreService`)
- `WinCoreService::new(hooks: Arc<dyn VisionHooks>) -> AgyResult<Self>`
  Spawns a dedicated STA COM worker thread (`CoInitializeEx(..., COINIT_APARTMENTTHREADED)`), sets Per-Monitor V2 DPI awareness, creates the hidden `"AGY shell command"` STA HWND, and instantiates `CUIAutomation8` (`IUIAutomation`) with a pre-built 12-property `IUIAutomationCacheRequest` and `ControlViewWalker`.
- `WinCoreService::new_with_noop() -> AgyResult<Self>`
  Convenience constructor backed by `NoopVisionHooks` for headless/unit tests.
- `service.dispatch(method: &str, args: &Value) -> AgyResult<Value>`
  Dispatches any native method (`windows`, `observe`, `find`, `read`, `query`, `act`, `capture`, `system`, `session`, `batch`, `lease`, `presentation`, `ocr`) serialized onto the dedicated STA thread.
- `service.dispatch_with_hooks(method: &str, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value>`
  Per-call `&dyn VisionHooks` override via synchronous two-channel `StaHookBridge` RPC (zero `unsafe` lifetime transmutation).
- `impl HostBridge for WinCoreService`
  Directly satisfies `agy_protocol::HostBridge` (`request` + `generation`) for seamless wiring into `agy-quickjs` (`HostBridgeBackend`) and the Phase 2 MCP server.

### Pure/Utility Exports
- `is_control_mutation(method, args) -> bool`
- `build_cf_html_payload(fragment) -> Vec<u8>`
- `match_ocr_targets(lines, query, exact) -> Vec<OcrTargetMatch>`
- `page_overlap(previous, current) -> usize` (KMP longest non-empty suffix/prefix overlap)
- `format_ui_tree(...)` & `format_owned_popup_tree(...)`
- `extended_frame_bounds(hwnd)` (`DwmGetWindowAttribute(DWMWA_EXTENDED_FRAME_BOUNDS)`), `interactive_desktop()`, `list_displays()`
- Re-exports from `agy_protocol`: `fold_search_text`, `matches_loose`, `normalize_role`, `VisionHooks`, `NoopVisionHooks`, `HostBridge`, `AgyError`, `AgyResult`.

## 2. 1-to-1 C# Source Mapping

| Ground-Truth C# File(s) | Rust Module (`src/`) | Responsibilities |
|---|---|---|
| `StaDispatcher.cs`, `DesktopService.cs` (`Dispatch`) | `sta.rs` | Dedicated STA COM thread, hidden command HWND, `WinCoreService`, `StaHookBridge`, `InputLease` & `USER_STOPPED` pre-flight gate |
| `DesktopService.cs` (`Resolve`, `Prune`, state records) | `state.rs` | `DesktopEngine` state store, guarded `@ref` cache (2m TTL + PID/start/runtimeId/type/autoId/ancestry/name verification), `build_stale_ref_details`, `find_rebind_candidates`, 30s observation & 10s capture pruning |
| `UiaElement.cs`, `Native.Advanced.cs` (`IAccessible`) | `uia.rs` | Safe wrappers over `CUIAutomation8`, `IUIAutomationCacheRequest`, `UiaElem`, all UIA patterns (`Invoke`, `Value`, `RangeValue`, `Toggle`, `Selection`, `SelectionItem`, `ExpandCollapse`, `Scroll`, `ScrollItem`, `Text`, `LegacyIAccessible`), `SAFEARRAY`/`VARIANT` RAII, MSAA `AccessibleObjectFromPoint` fallback |
| `DesktopService.cs` (`Observe`, `ListWindows`), `DesktopService.SurfaceTree.cs` | `observe.rs` | `windows`, `observe` (`items` + compact indented `tree` + automatic owned popup/dialog fusion + 30s `since` diff + `uia_blind` heuristic detection), `find` |
| `DesktopService.Filters.cs`, `LocalOcr.cs` (`MatchTargets`) | `filters.rs` | Role/name/automation_id/class_name/value/text/18-state filtering, Vietnamese diacritic-insensitive folding (`đ/Đ` + NFD marks), actionability ranking, minimal word-span OCR phrase matching |
| `DesktopService.Read.cs`, `DesktopService.cs` (`Capture`) | `read.rs` | `read` (`snapshot`, multi-page `ScrollPattern` 65%-step `collect` with KMP `page_overlap` & `reader_id` continuation, and `ocr` via `VisionHooks`), `capture` (with UIA SoM control harvesting & 10s token cache) |
| `DesktopService.Query.cs`, `DesktopService.WaitText.cs`, `DesktopService.cs` (`Batch`) | `query.rs` | `query` (`get`, `is`, `wait` across all 24 properties, `focused`, `text_wait`, `ocr_wait`, `window_wait`, `surface_wait`, `notification_wait`, `time_wait`, `watch`, `wait_event`), `batch` |
| `DesktopService.Events.cs`, `DesktopService.ProcessEvents.cs`, `UiaEvents.cs` | `events.rs` | `#[windows_core::implement]` COM event handlers (`IUIAutomationEventHandler`, `StructureChanged`, `FocusChanged`) on dedicated MTA thread + `ProcessMonitor` & `SurfaceMonitor` |
| `DesktopService.cs` (`Act`), `DesktopService.Input.cs`, `DesktopService.Selection.cs` | `act.rs` | Semantic & `background: true` silent UIA actions, physical mouse/keyboard actions, X-ray blocker diagnostics (`modal_dialog`, `covering_window`, `covering_control`, `blocking_surface`), non-destructive `paste`, `select_text` (`TextPattern` + `EM_SETSEL`), `click_mark`, `click_ocr`, `expect`, `observe_after`, `spawned_window`, presentation glides |
| `DesktopService.System.cs`, `DesktopService.Shell.cs` | `system.rs` | `status`, `permissions`, `version`, `launch` (PE subsystem + MSIX `ApplicationFrameHost` + loopback CDP port check), `close_app`, `close_window`, `window_info`, `list_apps`, `list_displays`, `focus_window`, `resize`, `move`, `minimize`, `maximize`, `restore`, DWM `snap_left`/`snap_right`/`center_window`, `set_topmost`, clipboard ops, shell surfaces, notifications, `cursor_*`, `control_*` |
| `NotificationReader.cs` | `notifications.rs` | WinRT `UserNotificationListener` toast reader + UIA Action Center card/group fallback scanner |
| `Native.Clipboard.cs` | `clipboard.rs` | Locked Win32 clipboard read/write (`CF_UNICODETEXT`, `CF_HDROP`, `CF_DIB`/`CF_DIBV5`/`PNG`), `save_clipboard_snapshot`/`restore_clipboard_snapshot`, `build_cf_html_payload`, `paste_with_saved_clipboard` (24 MiB backup + `GetClipboardSequenceNumber()` conditional restore) |
| `DesktopService.Session.cs`, `DesktopService.Lease.cs` | `session.rs` | Isolated multi-session state (`start`, `list`, `switch`, `info`, `reset`, `end`) & 95s `lease` (`begin`, `end`) |
| `DesktopService.Validation.cs` | `validation.rs` | Pre-dispatch schema + chord (`Ctrl+Alt+Delete`, unforced `Win+L`/`Alt+F4`) + batch + filesystem checks |
| `Native*.cs`, `InputLease.cs`, `ControlScope.cs` | `native.rs` | Win32 windowing, DWM, multi-stage `activate_window` with RAII `AttachThreadInput` detach, token integrity/elevation (`require_input_privilege`), `InputLease` named mutex, `OwnedInput` (`0x41475943`) Emergency-Stop key release, `SendInput`, `CreateProcessW`, `GetExtendedTcpTable` |
| `Program.cs` (`Arguments`) | `args.rs` | UTF-16 length-accurate argument extractors & safe surrogate-aware prefix slicing |

## 3. Safety & Parity Invariants
- **Zero `.unwrap()` / `.expect()` in library code**: Every COM, Win32, UTF-8/UTF-16, and lock operation returns `AgyResult<T>` or explicit fallback.
- **Documented `unsafe` boundaries**: Every `unsafe` block carries an explicit `// SAFETY:` invariant comment; raw Win32 handles (`HGLOBAL`, `OpenClipboard`, `AttachThreadInput`, `HANDLE`, `SAFEARRAY`, `VARIANT`) are managed by RAII drop guards.
- **`USER_STOPPED` Recovery Contract**: Pre-flight stop blocks mutating operations (`act`, `batch`, `read collect`, `lease`/`presentation begin`, mutating `system`, `open: true`) with `USER_STOPPED` (`{ "delivery": "not_sent" }`), while permitting read-only recovery operations (`windows`, `observe`, `find`, `capture`, `query`, `read snapshot`/`ocr`, read-only `system`, `session`). Mid-flight Escape interruption during input/waits reports `{ "delivery": "unknown", "stop_reason": "escape", "resume": "desktop_system control_resume" }`.
