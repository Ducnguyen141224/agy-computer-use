# `crates/agy-browser` — Porting & Parity Reference

Pure-Rust Chrome/Edge CDP 1.3 `BrowserController`, Local `ExtensionRelayHub`, `ExtensionHubClient`, and Chrome/Edge Native Messaging Host (`--native-host` / `--extension-hub-daemon`) for `agy-computer-use.exe`, replacing `playwright-core` and Node.js with zero runtime external dependencies.

---

## 1. Source-to-Rust Module & Item Correspondence

| Node.js Ground Truth (`D:\tool\computer-use-agy`) | Pure-Rust Module (`crates/agy-browser`) | Key Types & Entry Points |
|---|---|---|
| `src/native-host.mjs` + `src/extension-hub.mjs` (`ensureNativeMessagingHostRegistered`) | `src/native_host.rs` | `run_native_host_stdio`, `ensure_native_messaging_host_registered`, `encode_native_message`, `read_native_message_from`, `write_native_message_to` |
| `src/extension-hub.mjs` + `extension/background.js` wire contract | `src/extension_hub.rs` | `ExtensionRelayHub`, `ExtensionRelayHubOptions`, `ExtensionHubClient`, `HubInfo`, `ensure_extension_hub`, `read_alive_hub_state`, `run_extension_hub_daemon`, `loopback_http_json` |
| `playwright-core` Chromium CDP client (`crConnection`, `crPage`, `crInput`, `crDragDrop`) | `src/cdp.rs` | `CdpConnection`, `CdpEvent`, `CdpPage`, `IsolatedBrowserProcess`, `read_devtools_active_port_file`, `FrameRecord`, `RemoteElementHandle`, `ElementInfo`, `RectBox`, `IntBounds`, `JsDialogInfo` |
| `src/browser-controller.mjs` DOM evaluation callbacks | `src/js_snippets.rs` | `INTERACTIVE_SELECTOR`, `VISIBILITY_WORLD_NAME`, `VISIBILITY_HOOK_SOURCE`, `SNAPSHOT_WALK_FN`, `LOCATOR_QUERY_FN`, `ACTIONABILITY_CHECK_FN`, `FILL_ELEMENT_FN`, `PASTE_ELEMENT_FN`, `SELECT_TEXT_FN`, `SELECT_OPTION_FN`, `SCROLL_TARGET_FN`, `READ_DOM_TEXT_FN` |
| `src/browser-controller.mjs` (`BrowserController`) | `src/controller.rs` | `BrowserController` (`impl agy_protocol::BrowserBackend + Send + Sync`), `ChromeProfileInfo`, `CustomConnectHook` |
| `src/browser-controller.mjs` & `src/extension-hub.mjs` path/profile helpers | `src/util.rs` | `AGY_EXTENSION_ID`, `AGY_EXTENSION_ORIGIN`, `AGY_NATIVE_HOST_NAME`, `DEFAULT_BANNER_CAPTION`, `agy_app_data_dir`, `hub_state_file_path`, `agy_extension_dir`, `find_chrome_executable`, `find_edge_executable`, `is_extension_installed_in_chrome_profile`, `find_chrome_profiles_with_extension`, `build_diacritic_regex_pattern`, `bounded` |

---

## 2. Binary CLI Wiring Guide for `agy-computer-use.exe` (`@bootstrap-integrator`)

1. **CLI Sub-modes (dispatch early in `main()` before starting MCP stdio server)**:
   - `--native-host`: Chrome/Edge passes `chrome-extension://mpgcmkbhhailhoejnoojlllppnibibok/` as a positional arg alongside `--native-host`. Check `std::env::args().any(|a| a == "--native-host")` and call `agy_browser::run_native_host_stdio().await`.
   - `--extension-hub-daemon`: Background singleton `ExtensionRelayHub` spawned on demand when neither an MCP server nor another native host owns `%LOCALAPPDATA%\agy-computer-use\extension-hub.json`. Check `std::env::args().any(|a| a == "--extension-hub-daemon")` and call `agy_browser::run_extension_hub_daemon().await`.
2. **Startup Registration**:
   - On MCP server startup (when not under `AGY_DESKTOP_TEST_SCOPE`), call `let _ = agy_browser::ensure_native_messaging_host_registered(false, None);` (or let `ensure_extension_hub` register it automatically on first `existing` session start).
   - Writes `%LOCALAPPDATA%\agy-computer-use\native-host.cmd` (`"<agy-computer-use.exe>" --native-host %*`) and `%LOCALAPPDATA%\agy-computer-use\com.antigravity.computer_use.json` (`allowed_origins: ["chrome-extension://mpgcmkbhhailhoejnoojlllppnibibok/"]` — exact constant `AGY_EXTENSION_ID = "mpgcmkbhhailhoejnoojlllppnibibok"`), and registers `HKCU\Software\Google\Chrome\NativeMessagingHosts\com.antigravity.computer_use` and `HKCU\Software\Microsoft\Edge\NativeMessagingHosts\com.antigravity.computer_use`.
3. **Constructing & Operating `BrowserController`**:
   - `let browser = Arc::new(BrowserController::new(host_bridge));` (`host_bridge: Arc<dyn agy_protocol::HostBridge>`).
   - Implements `agy_protocol::BrowserBackend` (`execute(tool_name, args)` -> `AgyResult<Value>`) for `QuickJS` `desktop_run` workflows (`browser.*`), plus full MCP envelope `browser.request(tool_name, args, Some(cancel_token)).await -> Value` (`{ ok: true, data }` / `{ ok: false, error }`).
   - Escape / `USER_STOPPED` callback hookup: call `browser.stop("USER_STOPPED").await` whenever `VisionEngine` fires `on_control_stopped`, and call `browser.shutdown().await` on server exit.
   - Workflow activity lease hooks for `desktop_run`: `browser.begin_workflow_activity(label).await`, `browser.end_workflow_activity().await`, `browser.scoped()`.

---

## 3. Parity Invariants & Chromium CDP 1.3 Engineering Details

- **Extension Relay Security Boundaries**:
  - `ExtensionRelayHub` binds strictly to `127.0.0.1` (`port: 0` or saved port), persists 0600-equivalent user-local state in `%LOCALAPPDATA%\agy-computer-use\extension-hub.json`, and cleans up its state file if PID matches on shutdown.
  - Rejects any HTTP control request carrying an `Origin` header with `403 FORBIDDEN`; rejects missing/invalid `Authorization: Bearer <clientToken>` with `401 UNAUTHORIZED`.
  - Peeks raw HTTP upgrade headers on TCP sockets prior to WebSocket handshake: drops `/cdp/<sessionToken>` sockets immediately if ANY `Origin` header is present, and drops `/extension` sockets unless `Origin == chrome-extension://mpgcmkbhhailhoejnoojlllppnibibok` AND `?token=<256-bit extToken>` matches in constant time.
  - Sends 20s WebSocket `Ping` keepalives and tracks `Pong` liveness (`45s` timeout) plus multi-profile `instanceId` & `profileEmail` routing.
- **Tab Isolation, `Antigravity` Tab Groups & Fail-Closed Claiming**:
  - Never enumerates or touches user tabs unless `list_user_tabs` + `claim_tab` (`candidate_id`, `expected_url`, `expected_title`) is explicitly invoked; `claim_tab` fails closed with `CLAIM_MISMATCH` if live URL or title diverged.
  - Popups opened from owned tabs (`window.open` / `target="_blank"`) are quarantined (`POPUP_NOT_ADOPTED`) until `browser_tabs adopt`, and closed automatically at `browser_session end` unless adopted + preserved (`keep_open` / `mark_deliverable`).
  - Preserved tabs (`claimed_user_tab` or `keep_open: true`) remain open at `browser_session end` and have `chrome.debugger` cleanly detached via `release-preserved`.
- **Direct CDP 1.3 Replacements for `playwright-core`**:
  - Frame & OOPIF tracking via `Page.getFrameTree` + `Target.setAutoAttach { flatten: true }` + `Runtime.executionContextCreated` (`(cdp_session_id, context_id) <-> frame_id`), supporting `frame_id` selection and `include_iframes: true`.
  - Guarded `b1..bN` element refs backed by CDP `objectId` handles in `"agy-refs"` object group with live tag/role/type identity verification and 60s expiry (`STALE_BROWSER_REF`).
  - HTML5 Drag & Drop via `Input.setInterceptDrags { enabled: true }` -> `Input.dragIntercepted` -> `Input.dispatchDragEvent` (`dragEnter`, `dragOver`, `drop`), with automatic fallback to `Input.dispatchMouseEvent` interpolation for pointer-event drags.
  - Non-blocking synchronous JS dialog handling (`alert`/`confirm`/`prompt`): input dispatch races against `Page.javascriptDialogOpening` so `browser_act` returns `verification: "pending_dialog"` promptly instead of deadlocking until dialog dismissal.
  - CSS-pixel `Page.captureScreenshot` scaling (`clip.scale = visualViewport.scale / deviceScaleFactor` across full `viewportSize` / `window.innerWidth x window.innerHeight`, with `--enable-features=CDPScreenshotNewSurface` and `captureBeyondViewport` fallback for background tabs).
  - Isolated-world `__agy_tab_scope` visibility watcher (`Runtime.addBinding { name: "__agyVis" }`) + `Emulation.setFocusEmulationEnabled { enabled: true }` + 180Hz tab-scoped virtual cursor cues via `HostBridge`.

---

## 4. Test Correspondence (`tests/browser_parity.rs`)

| JS Test (`tests/browser.test.mjs`, `tests/extension-hub.test.mjs`, `scripts/extension-smoke.mjs`) | Rust Test (`crates/agy-browser/tests/browser_parity.rs`) |
|---|---|
| URL guard (`file:`, `javascript:`, `data:`, relative, credentials, non-ASCII punycode) | `url_guard_rejects_local_files_scripts_relative_urls_and_embedded_credentials` |
| Native Messaging 4-byte UInt32LE framing & 1 MiB cap | `native_messaging_4byte_le_framing_roundtrips_and_enforces_size_limit` |
| Vietnamese diacritic regex folding & Chrome `Preferences` extension detection | `vietnamese_diacritic_regex_and_chrome_profile_preference_inspection` |
| `ExtensionRelayHub` `Origin` (`403` / socket drop) & `Bearer` / `extToken` security | `extension_relay_hub_enforces_strict_origin_and_token_security_boundaries` |
| `ExtensionRelayHub` CDP multiplexing, `Antigravity` Tab Group, `claim_tab` fail-closed, `release-preserved` | `extension_relay_hub_bridges_pure_rust_cdp_tab_groups_claim_and_preserved_release` |
| `existing` Chrome failure -> `CHROME_CONNECTION_REQUIRED` (`fallback_opened: false`, scope reset) | `existing_chrome_connection_failure_never_falls_back_and_resets_scope` |
| Hung `presentation begin` timeout -> immediate late-token `presentation end` release | `late_presentation_lease_is_released_after_timeout_and_cannot_create_tab` |
| Full live headless Chrome/Edge E2E parity (multi-tab isolation, password redaction, shadow DOM, cross-origin iframe, Vietnamese Unicode fill/submit, `check`/`uncheck`/`select_option`/`press`/`type`, scroll, HTML5 drag & drop, ambiguous/not-found candidates, DOM replacement `STALE_BROWSER_REF`, popup quarantine + `adopt`, `confirm` + `prompt` dialogs, Set-of-Marks PNG + `click_mark` single-use, Smart SPA `contenteditable` + diacritic locator + `observe_after: "diff"`, `paste`, `select_text`, `ocr` + `click_ocr`, `RECONCILIATION_REQUIRED` / `FRESH_READ_REQUIRED` / `reconcile`, `CancellationToken` tab close, `USER_STOPPED` wait interruption) | `live_headless_browser_pure_rust_cdp_full_e2e_parity` |
| Persistent named profile cookie retention + `handoff`/`resume_handoff` + live `existing` Chrome direct-CDP `reused_connection: true`, `list_user_tabs`, fail-closed `claim_tab`, and `mark_deliverable` preservation | `live_headless_existing_cdp_connection_reuse_claim_tab_handoff_and_profile_persistence` |
