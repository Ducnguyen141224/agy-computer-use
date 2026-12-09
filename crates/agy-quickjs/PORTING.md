# Porting Notes — `agy-quickjs`

## Scope & Parity Contract

`crates/agy-quickjs` ports 100% of:
1. `src/workflow-runtime.mjs` + `src/runtime-worker.mjs` (`WorkflowRuntime`, QuickJS ES2023 sandbox, `globalThis.state`, `globalThis.desktop`, `globalThis.browser`, stateful `desktop.bindApp` and `browser.bindTab` / `browser.openTab` handles).
2. `src/desktop-controller.mjs` (`#run`, `#session`, `#epoch`, `mutates`, `browserMutates` -> `WorkflowPool`, `WorkflowBackend`, `HostBridgeBackend`).

## Item Correspondence

| Source (JS) | Port (Rust / C) | Notes |
|---|---|---|
| `src/workflow-runtime.mjs` (`WorkflowRuntime`) | `src/runtime.rs` (`WorkflowRuntime`, `RunOptions`, `WorkflowOutcome`, `CancelToken`) | Dedicated 4 MiB OS worker thread owning one isolated QuickJS-NG heap in RAM; preemptible `'static` host dispatch (`run` / `run_result`) plus borrowed-stack host dispatch (`run_borrowed`). |
| `src/runtime-worker.mjs` (`newAsyncRuntime`, bootstrap IIFE) | `csrc/agy_qjs_bridge.c`, `src/ffi.rs`, `src/bootstrap.rs` | Native QuickJS-NG C11 engine (`dtoa.c`, `libregexp.c`, `libunicode.c`, `quickjs.c`, no `quickjs-libc.c`) with 32 MiB `JS_SetMemoryLimit`, 1 MiB 64-bit `JS_SetMaxStackSize`, `JS_SetInterruptHandler`, and uncatchable `JS_ThrowInternalError` on workflow cancellation/timeout. |
| `src/desktop-controller.mjs` (`#run`, `#session`, `#epoch`, `mutates`) | `src/pool.rs` (`WorkflowPool`, `WorkflowBackend`, `HostBridgeBackend`, `is_desktop_mutating`, `is_browser_mutating`) | Session-keyed runtime pool + `"__browser__"` namespace, `max_steps` (default 30, max 120), `emit` budget (8 emits, <= 4000 UTF-16 chars each), 120,000-char step arg cap, 2-image artifact budget with `image` -> `image_index` stripping, `WORKFLOW_HALTED` latch across `try/catch`, `TaskContext` recording/uncertainty/reconciliation, and fail-closed `LEASE_RELEASE_UNKNOWN` handling. |

## Security & Hardening Preserved / Enhanced

- **Zero host ambient authority**: `quickjs-libc.c` is excluded at build time; `process`, `require`, `fetch`, `WebAssembly`, and `__desktopCall` are all `undefined` inside guest scripts and `Function(...)` constructors.
- **Prototype & JSON poisoning immunity**: All intrinsics (`JSON.stringify`, `JSON.parse`, `Function`, `Object.assign`, `Object.entries`, `Object.freeze`, `Array.isArray`, `String.prototype.*`, `Array.prototype.*`, `RegExp.prototype.test`) are bound inside the startup closure before guest execution. `Object.prototype.toJSON` and `Array.prototype.toJSON` carry non-configurable accessor shields that ignore prototype-level poisoning while permitting per-instance own `toJSON` methods.
- **32 MiB OOM recovery**: `agy_qjs_bridge.c` runs `JS_RunGC` on exception unwind and grants temporary 1 MiB formatting headroom while extracting error messages so filling `globalThis.state` up to 32 MiB never crashes or starves error reporting.
- **`app.all(filter, snap)`**: Added on `desktop.bindApp` handles alongside `app.find`, `app.one`, and `app.best` for symmetry with `tab.all(filter, snap)`.

## Test Correspondence & Verification

- `src/lib.rs` (`#[cfg(test)] mod tests`): Ports every QuickJS and `desktop_run` test from `tests/runtime.test.mjs` and `scripts/workflow-smoke.mjs` (guest state retention, CPU infinite-loop & caught infinite-loop termination, 32 MiB local & `state` OOM, stack overflow, 16,000-char return cap, Promise rejection, code-breakout & `JSON.stringify`/`Object.prototype` tampering, Vietnamese diacritic folding & ranked `best`/`one`, OCR/snap/waitFor/fillForm helpers, `bindApp` & `bindTab` diff tracking, caught postcondition `WORKFLOW_HALTED` latch + `RECONCILIATION_REQUIRED`, `LEASE_RELEASE_UNKNOWN`, in-flight mutation timeout uncertainty, browser-scope isolation, capture `artifacts` stripping, and live `CancelToken` preemption).
- `tests/differential_parity.rs`: Runs 25 multi-step workflow scenarios side-by-side through both Node (`src/workflow-runtime.mjs`) and Rust (`agy_quickjs::WorkflowRuntime`), comparing `ok`, `value`, `error.code`, `error.message`, and every recorded `(method, args)` bridge call (`25/25` exact matches, `0` divergences).
- Note on Miri: `QjsEngine` crosses a compiled C11 FFI boundary (`libagy_quickjs_c.a`), which Miri cannot execute; all FFI boundary pointers use synchronous borrowed slices with `catch_unwind` guards and zero cross-allocator `malloc`/`free`.
