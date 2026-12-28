---
name: agy-computer-use
description: Operate live Windows desktop GUI apps (UIA3, WGC Set-of-Marks, clipboard, notifications, tray) and work tabs in the user's running signed-in Chrome or isolated Chrome/Edge with smooth 180Hz native visual indicators and QuickJS workflows. Use when interacting with Windows GUI apps, native dialogs, authenticated Chrome sessions, or live visual browser/desktop tasks. Don't use for codebase file edits, CLI builds/tests/git, or static web documentation searches (use read_file, edit_file, run_command, or search_web instead).
---

# Windows & Chrome Computer Use (`agy-computer-use`)

Call `agy-computer-use` tools directly on **Turn 1** via `call_mcp_tool` (`ServerName: "agy-computer-use_agy-computer-use"`; `desktop_windows` is eager). **Do NOT waste turns reading `<tool>.json` schema files or calling `desktop_help` on standard flows** — use the verified schemas and QuickJS cheat-sheet below (consult `<appDataDir>/mcp/agy-computer-use_agy-computer-use/<tool>.json` or `desktop_help` only for rare edge operations like `browser_dialog`, `desktop_context`, or tray/notification queries).

## Direct Turn-1 `call_mcp_tool` Signatures
- **`browser_session`**: `{ operation: "start"|"end"|"info"|"handoff"|"resume_handoff", chrome_profile?: "<dir|email>", handoff_note?: "..." }` (always omit `connection` so it defaults to `"existing"` on the user's running Chrome).
- **`desktop_run`**: `{ code: "<synchronous QuickJS body>", browser_once?: "existing", max_steps?: 1..120, timeout_ms?: 100..90000 }`.
- For self-contained Chrome tasks without an active session, use one `desktop_run` with `browser_once: "existing"`. Batch reads, scrolling and verification in the script and return compact results. The host ends this session automatically, including on error. Use manual sessions for follow-up steps or login.
- Chrome 2.0: t.live({max_chars:1800}) reads compact main-page text. For dynamic updates take const prev=t.live(), act once, then const change=t.live({after:prev.revision,wait_ms:1200}). Return only the needed text or change.lines. A delta replaces remove lines at zero-based at. A full result replaces the baseline. Unchanged, truncated or unrelated changes do not verify success. Check the requested effect, use t.wait for specific targets and t.tree for controls. Never retry an uncertain action.
- For dynamic feeds use t.collect({scrolls:2,contains:"keyword",max_chars:1800}) in one desktop_run. Omit contains to read all unique lines. Use tail:true in live reads for appended text. Keep budgets small. Use OCR only for visual-only content; avoid screenshots unless necessary.
- **`browser_tabs`**: `{ operation: "new"|"list"|"activate"|"navigate"|"back"|"forward"|"reload"|"close"|"mark_deliverable"|"list_user_tabs"|"claim_tab", url?: "...", tab_id?: "...", keep_open?: true, timeout_ms?: 500..10000 }` (`timeout_ms` max is **`10000`**).
- **`browser_read`**: `{ tab_id: "...", operation: "snapshot"|"text"|"ocr"|"live", after?: string, wait_ms?: 0..5000, tail?: boolean, format?: "items"|"tree", include_text?: false, include_iframes?: true, max_chars?: 4000 }`.
- **`browser_act`**: `{ tab_id: "...", action: "click"|"right_click"|"double_click"|"hover"|"fill"|"clear"|"type"|"paste"|"select_text"|"press"|"check"|"uncheck"|"select_option"|"scroll"|"mouse_wheel"|"drag"|"click_point"|"mouse_move"|"drag_point"|"click_mark"|"click_ocr", ref?: "b1", locator?: { role?, name?, exact?: false }, text?: "...", html?: "...", key?: "...", direction?: "down"|"up", amount?: 650, observe_after?: "none"|"diff"|"snapshot" }` (note: `click_point`/`mouse_move`/`click_mark` require `capture_id` from `browser_capture` or `browser_read ocr`).
- **`browser_wait`**: `{ tab_id: "...", condition: "visible"|"hidden"|"text"|"url"|"title"|"ocr_text", ref?: "b1", locator?: {...}, equals?: "...", timeout_ms?: 250..15000 }` (no `"timeout"` condition — use `tab.sleep(ms)` inside `desktop_run` for timed pauses).
- **`desktop_observe` / `desktop_read` / `desktop_act` / `desktop_system`**:
  - `desktop_observe`: `{ window_id: "...", format?: "tree"|"flat", depth?: 5, since?: "s-1" }`.
  - `desktop_read`: `{ operation: "ocr"|"snapshot"|"collect"|"clipboard"|"notifications", window_id?: "..." }`.
  - `desktop_act`: `{ action: "click"|"fill"|"set_value"|"paste"|"select_text"|"type"|"press"|"click_ocr"|"click_mark"|"focus_window", window_id?: "...", ref?: "@1:2", text?: "...", key?: "...", background?: true, observe_after?: "diff" }`.
  - `desktop_system`: `{ operation: "control_end"|"status"|"version"|"launch"|"focus_window"|"snap_left"|"snap_right"|"center_window", executable?: "...", args?: [...], window_id?: "..." }`.

## QuickJS `desktop_run` Cheat-Sheet & Long-Task Anti-Bloat
- **Synchronous QuickJS + Zero-CPU `sleep(ms)`**: No `async`/`await`/`Promise`/`setTimeout`. Use **`tab.sleep(ms)` / `browser.sleep(ms)` / `app.sleep(ms)` / `desktop.sleep(ms)`** (`0..15000` ms; zero step-budget cost, wakes within `25ms` on `Escape`).
- **Scope Rule**: While `browser_session` is active, `desktop_run` runs in **browser scope** (`browser.*` / `tab.*` only; calling `desktop.*` throws `BROWSER_SCOPE_ACTIVE`, and `browser.session({ operation: "end" })` must be called outside `desktop_run`).
- **Browser Handle (`const tab = browser.openTab(url, { keep_open?: true })` — tự tái sử dụng tab trùng URL trong cùng phiên, hoặc `browser.bindTab(tabId)`)**:
  - Inspect: `tab.url()`, `tab.title()`, `tab.tree({ include_iframes?: true })`, `tab.snapshot({ include_text: false })`, `tab.text({ max_chars: 4000 })` (trả `{ text, url, title }`), `tab.ocr()`.
  - Locate (Vietnamese diacritic-insensitive with `exact: false`): `tab.one({ role: "button", name: "tim kiem", exact: false })`, `tab.best({ role, name })`, `tab.all({ role })`.
  - Act & Wait: `tab.click(target, { observe_after: "diff" })`, `tab.clickOcr(text)`, `tab.fill(target, text)`, `tab.paste(target, text, { html? })`, `tab.selectText(target, text, { prefix?, suffix? })`, `tab.fillForm({ "ho ten": "..." })`, `tab.press("Enter")`, `tab.scroll("down", 650)` (auto-switches from 180Hz smooth scroll to `2ms` instant scroll when Chrome is covered), `tab.wait({ condition: "text", equals: "Done", timeout_ms: 8000 })`, `tab.sleep(600)`, `tab.markDeliverable()`, `browser.emit(summary)` (tối đa `8000` ký tự JSON mỗi emit — nên tóm tắt gọn `<= 2 KB`).
- **Desktop Handle (`const app = desktop.bindApp(queryOrId, { wait_ms: 5000 })`)**:
  - Inspect & Locate: `app.tree({ depth: 5 })`, `app.observe({ diff: true })`, `app.ocr()`, `app.one({ role, name, exact: false })`, `app.best({ role, name })`, `app.all({ role })`.
  - Act & Wait: `app.click(target, { background?: true })`, `app.clickOcr(text)`, `app.fill(target, text)`, `app.paste(target, text, { html? })`, `app.selectText(target, text, { prefix?, suffix? })`, `app.fillForm(obs, fields)`, `app.press("Enter")`, `app.snap("left"|"right"|"center")`, `app.waitFor({ text: "Ready", source: "ocr", timeout_ms: 10000 })`, `app.sleep(500)`, `desktop.emit(summary)`.
- **Anti-Context-Bloat on Long Tasks**: Filter, paginate, and loop inside QuickJS RAM (`state`, `tab.tree()`, `include_text: false`, `observe_after: "diff"`) and return **only compact distilled JSON (`<= 2 KB`)** instead of returning raw DOM/UIA snapshots across turns. Delegate 15+ step exploratory UI workflows to `computer-operator` so raw trees and captures stay out of the main chat context.

## Safety, Profile Selection & Cleanup
- If `CHROME_PROFILE_SELECTION_REQUIRED` is returned, immediately ask the user which Chrome profile (`Name (email)`) to open via `ask_question`, then call `browser_session { operation: "start", chrome_profile: "<chosen dir or email>" }`.
- Use `browser_session handoff` / `resume_handoff` for login/2FA/CAPTCHA (never solve CAPTCHAs).
- For manual sessions only, call `browser_session { operation: "end" }` and `desktop_system { operation: "control_end" }` once at the end. Never auto-resume after `USER_STOPPED` (`Escape`) without a new user instruction.
