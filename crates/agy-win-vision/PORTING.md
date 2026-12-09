# `agy-win-vision` Porting Notes (`PORTING.md`)

## 1. Source-to-Rust Item Correspondence

| Original C# File (`D:\tool\computer-use-agy\native\`) | Rust Module (`crates/agy-win-vision/src/`) | Key Types & Functions |
|---|---|---|
| `WindowCapture.cs` | `capture.rs` | `wgc_is_supported`, `capture_window_wgc_or_printwindow`, `capture_print_window`, `dispose_shared_d3d11`, `extended_frame_bounds` (`IGraphicsCaptureItemInterop::CreateForWindow` / `CreateForMonitor` + D3D11 Hardware/WARP device + staging texture copy) |
| `DesktopService.DisplayCapture.cs` | `capture.rs` | `execute_capture_display`, `capture_screen_bitblt` (`BitBlt` + WGC `CreateForMonitor` fallback, display geometry & window baseline verification) |
| `DesktopService.Som.cs` | `capture.rs`, `lib.rs` | `fuse_and_annotate_som`, `CaptureStore`, `execute_capture_window`, `execute_ocr_window`, `is_window_cleanly_visible_on_screen` (`mode: "auto"` 5-point fast screen-pixel path, 35% IoU UIA+OCR deduplication, 10s single-use `capture_id`) |
| `LocalOcr.cs` | `ocr.rs` | `recognize_bitmap`, `recognize_png_bytes`, `resolve_ocr_engine`, `to_software_bitmap` (`CryptographicBuffer` -> `SoftwareBitmap` in RAM), `match_ocr_targets` (`0.95 * minH` gap phrase splitting, visual row-band grouping, exact phrase guard, Vietnamese NFD diacritic fallback) |
| `ControlPresentation.cs`, `ControlScope.cs`, `InputLease.cs`, `Native.Desktop.cs` | `hooks.rs`, `overlay.rs` | `SafetyController` (`WH_KEYBOARD_LL` `VK_ESCAPE` + `WH_MOUSE_LL` `LLMHF_INJECTED` filter & `INPUT_TAG = 0x41475943` guard), `is_interactive_desktop` (`OpenInputDesktop` `"Default"` verification), `InputLease`, `control_scope_suffix` |
| `PointerPresenter.cs` | `trajectory.rs`, `canvas.rs`, `overlay.rs` | `MinimumJerkTrajectory` (`10t^3 - 15t^4 + 6t^5` C2 Quintic Hermite + C1 lateral arc), `HighResFrameClock` (`CreateWaitableTimerExW` 180–240Hz pacing), `build_pointer_aura`, `paint_pointer_frame` (click ripple, type rings, directional scroll chevrons, tab viewport clip) |
| `BannerPresenter.cs`, `HighlightPresenter.cs`, `PresentationTheme.cs`, `LayeredSurface.cs`, `PresentationDispatcher.cs` | `types.rs`, `canvas.rs`, `overlay.rs` | `PresentationTheme` (`#31A8FF`, `#F7FCFF`), `PremultipliedBgraCanvas`, `LayeredSurface` (`CreateDIBSection` + `UpdateLayeredWindow` `ULW_ALPHA`), `paint_codex_screen_frame`, `paint_status_banner`, `paint_highlight_box`, `WDA_EXCLUDEFROMCAPTURE` |
| `CursorOverlay.cs`, `DesktopService.Cursor.cs`, `DesktopService.Presentation.cs` | `overlay.rs`, `trajectory.rs` | `CursorProfile`, `CustomCursorMotion`, `OverlayController::presentation_request` (`begin`, `end`, `cue`, `tab_visibility`, `promote_window`, `begin_desktop`, `approach`/`glide`, `caret`), `cursor_config` / `cursor_status` / `cursor_remove` |

## 2. Intended Improvements & Quirks Preserved

- **Pure-Rust Premultiplied BGRA32 & `WDA_EXCLUDEFROMCAPTURE`**: Replaces `System.Drawing` / GDI+ and WinForms `TransparencyKey = Color.Magenta` with pure-Rust analytical SDF premultiplied BGRA32 rendering (`B <= A, G <= A, R <= A`) uploaded into top-down 32bpp DIBSections via `UpdateLayeredWindow(ULW_ALPHA)`. Every overlay HWND (`border`, `banner`, `pointer`, `highlight`, `custom`) sets `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` immediately on creation so captures never photograph the overlay itself.
- **Validation Quirk Preserved**: Even though custom cursor profiles now render through true premultiplied per-pixel alpha instead of a WinForms color key, `#FF00FF` (magenta) continues to be rejected in `cursor_config` with `"Cursor colors use #RRGGBB; magenta is reserved for transparency."` to preserve 100% validation parity with `DesktopService.Cursor.cs`.
- **180–240Hz Target Frame Pacing**: `get_display_metrics_for_point` paces `HighResFrameClock` at `refresh_hz.max(180).clamp(180, 240)` Hz using `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`.
- **Zero `.unwrap()` / `.expect()` in Library Code**: All fallible Win32, D3D11, WinRT, and JSON operations return typed `AgyResult<T>` (`Result<T, AgyError>`). Every `unsafe` block carries an explicit `// SAFETY:` invariant comment.

## 3. Verification

Executed standalone against `--manifest-path crates/agy-win-vision/Cargo.toml --target-dir target-vision`:
- `cargo test`: **6/6** unit & live Windows integration suites passed:
  1. `minimum_jerk_trajectory_endpoints_c2_continuity_and_fitts_duration`
  2. `premultiplied_bgra32_renderers_uphold_alpha_invariants_and_viewport_clipping`
  3. `capture_store_single_use_expiry_ring_eviction_and_hybrid_som_fusion`
  4. `in_ram_windows_ocr_recognizes_synthetic_png_splits_phrases_and_guards_exact_matches` (live WinRT `Windows.Media.Ocr` in RAM on synthetic ClearType PNG + `"Save"` vs `"Don't Save"` exact guard + Vietnamese diacritic folding)
  5. `control_lifecycle_stop_latch_and_cursor_profile_validation`
  6. `live_win32_window_capture_display_capture_and_wda_overlay_policy` (live display capture, live Win32 window WGC/`PrintWindow` + Set-of-Marks + single-use token consumption, Dual Cursor browser border suppression, and live `GetWindowDisplayAffinity == WDA_EXCLUDEFROMCAPTURE` verification across all 5 overlay HWNDs)
- `cargo clippy --all-targets -- -D warnings`: clean (0 warnings).
- `cargo fmt --check`: clean.
