//! Pure-Rust port of all 22+ C ABI DLL probes (`ffi/agy_desktop.h` -> `agy_desktop.dll`).
//!
//! Dynamically loads the compiled `agy_desktop.dll` via Win32 `LoadLibraryW` + `GetProcAddress`
//! and exercises every exported `cdecl` entry point (`agy_init`, `agy_client_create`, `agy_call`,
//! `agy_free`, `agy_client_destroy`):
//! - ABI version & pre-init guards, pointer/syntax/JSON depth (40 vs 41)/path/pipe validation,
//! - Auto-spawning the real `agy-computer-use.exe --daemon --pipe <name>` process over Named Pipes,
//! - Live UIA3 Unicode Vietnamese edit (`"C ABI tiếng Việt"`), real in-memory PNG window capture,
//!   batch preflight rejection preserving prior state, pretty + `\v` (`0x0B`) JSON compaction,
//!   4-thread concurrent `agy_call` serialization on a single `*mut agy_client`, and clean daemon
//!   process exit after `shutdown`.

use agy_protocol::VisionHooks;
use agy_win_core::WinCoreService;
use agy_win_vision::VisionEngine;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde_json::{json, Map, Value};
use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use uuid::Uuid;
use windows::Win32::Foundation::{
    CloseHandle, FreeLibrary, HANDLE, HINSTANCE, HMODULE, HWND, INVALID_HANDLE_VALUE, LPARAM,
    LRESULT, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Storage::FileSystem::{
    FlushFileBuffers, ReadFile, WriteFile, PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, GetCurrentThreadId, OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, PostQuitMessage,
    PostThreadMessageW, RegisterClassW, ShowWindow, TranslateMessage, CS_HREDRAW, CS_VREDRAW,
    ES_AUTOHSCROLL, ES_LEFT, HMENU, MSG, SW_SHOW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE,
    WM_DESTROY, WNDCLASSW, WS_BORDER, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_TABSTOP, WS_VISIBLE,
};
use windows_core::{PCSTR, PCWSTR};

#[repr(C)]
struct AgyClientOpaque {
    _private: [u8; 0],
}

type FnAgyInit = unsafe extern "C" fn(abi_version: c_uint) -> c_int;
type FnAgyClientCreate = unsafe extern "C" fn(
    helper_exe: *const u16,
    pipe_name: *const u16,
    result: *mut *mut AgyClientOpaque,
) -> c_int;
type FnAgyCall = unsafe extern "C" fn(
    client: *mut AgyClientOpaque,
    method: *const c_char,
    params_json: *const c_char,
    response: *mut *mut c_char,
) -> c_int;
type FnAgyFree = unsafe extern "C" fn(response: *mut c_char);
type FnAgyClientDestroy = unsafe extern "C" fn(client: *mut AgyClientOpaque);

struct LoadedAgyDll {
    module: HMODULE,
    init: FnAgyInit,
    create: FnAgyClientCreate,
    call: FnAgyCall,
    free: FnAgyFree,
    destroy: FnAgyClientDestroy,
}

// SAFETY: Exported C ABI functions in `agy_desktop.dll` are thread-safe (`agy_call` serializes per client via SRWLOCK/Mutex).
unsafe impl Send for LoadedAgyDll {}
unsafe impl Sync for LoadedAgyDll {}

impl Drop for LoadedAgyDll {
    fn drop(&mut self) {
        if !self.module.is_invalid() {
            unsafe {
                let _ = FreeLibrary(self.module);
            }
        }
    }
}

fn wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn ensure_ffi_and_server_artifacts() -> (PathBuf, PathBuf) {
    let root = repo_root();
    let candidates = [
        (
            root.join("target").join("release").join("agy_desktop.dll"),
            root.join("target")
                .join("release")
                .join("agy-computer-use.exe"),
        ),
        (
            root.join("ffi").join("bin").join("agy_desktop.dll"),
            root.join("target")
                .join("release")
                .join("agy-computer-use.exe"),
        ),
        (
            root.join("target").join("debug").join("agy_desktop.dll"),
            root.join("target")
                .join("debug")
                .join("agy-computer-use.exe"),
        ),
    ];

    for (dll, exe) in &candidates {
        if dll.exists() && exe.exists() {
            return (dll.clone(), exe.clone());
        }
    }

    let status = Command::new("cargo")
        .current_dir(&root)
        .args(["build", "-p", "agy-ffi", "-p", "agy-server"])
        .status()
        .expect("run cargo build -p agy-ffi -p agy-server");
    assert!(status.success(), "cargo build -p agy-ffi -p agy-server failed");

    let dll = root.join("target").join("debug").join("agy_desktop.dll");
    let exe = root
        .join("target")
        .join("debug")
        .join("agy-computer-use.exe");
    assert!(dll.exists(), "missing built DLL at {}", dll.display());
    assert!(exe.exists(), "missing built EXE at {}", exe.display());
    (dll, exe)
}

impl LoadedAgyDll {
    fn load(dll_path: &Path) -> Self {
        let contract_raw = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("fixtures")
                .join("ffi_contract.json"),
        )
        .expect("read ffi_contract.json");
        let contract: Value = serde_json::from_str(&contract_raw).expect("parse ffi_contract.json");
        assert_eq!(contract["constants"]["AGY_ABI_VERSION"], 1);

        let wpath = wide_nul(&dll_path.to_string_lossy());
        let module = unsafe { LoadLibraryW(PCWSTR(wpath.as_ptr())) }
            .unwrap_or_else(|e| panic!("LoadLibraryW({}) failed: {e}", dll_path.display()));

        for sym in contract["exported_symbols"].as_array().unwrap() {
            let name = sym["name"].as_str().unwrap();
            let cname = CString::new(name).unwrap();
            let addr = unsafe { GetProcAddress(module, PCSTR(cname.as_ptr() as *const u8)) };
            assert!(
                addr.is_some(),
                "Probe 0 (exports present): missing symbol `{name}` in {}",
                dll_path.display()
            );
        }

        unsafe fn load_sym<T>(module: HMODULE, name: &[u8]) -> T {
            let proc = GetProcAddress(module, PCSTR(name.as_ptr()))
                .unwrap_or_else(|| panic!("missing symbol {:?}", std::str::from_utf8(name)));
            std::mem::transmute_copy(&proc)
        }

        unsafe {
            Self {
                module,
                init: load_sym(module, b"agy_init\0"),
                create: load_sym(module, b"agy_client_create\0"),
                call: load_sym(module, b"agy_call\0"),
                free: load_sym(module, b"agy_free\0"),
                destroy: load_sym(module, b"agy_client_destroy\0"),
            }
        }
    }

    fn raw_call(&self, client: *mut AgyClientOpaque, method: &str, json_body: &str) -> Result<String, c_int> {
        let c_method = CString::new(method).expect("method CString");
        let c_params = CString::new(json_body).expect("params CString");
        let mut resp_ptr: *mut c_char = ptr::null_mut();
        let status = unsafe {
            (self.call)(
                client,
                c_method.as_ptr(),
                c_params.as_ptr(),
                &mut resp_ptr,
            )
        };
        if status != 0 {
            assert!(resp_ptr.is_null(), "non-zero status must leave response null");
            return Err(status);
        }
        assert!(!resp_ptr.is_null(), "AGY_OK must populate response pointer");
        let text = unsafe { CStr::from_ptr(resp_ptr).to_string_lossy().into_owned() };
        unsafe {
            (self.free)(resp_ptr);
        }
        Ok(text)
    }

    fn request_pretty(&self, client: *mut AgyClientOpaque, method: &str, params: &Value) -> Value {
        let pretty = serde_json::to_string_pretty(params).expect("pretty JSON");
        let raw = self
            .raw_call(client, method, &pretty)
            .unwrap_or_else(|st| panic!("agy_call({method}) returned status {st}"));
        serde_json::from_str(&raw)
            .unwrap_or_else(|e| panic!("invalid JSON from agy_call({method}): {e} :: {raw}"))
    }
}

unsafe extern "system" fn ffi_edit_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

struct FfiEditWindow {
    tid: u32,
    pid: u32,
    join: Option<JoinHandle<()>>,
}

impl FfiEditWindow {
    fn spawn(title: &str) -> Self {
        let title_owned = title.to_string();
        let pid = unsafe { GetCurrentProcessId() };
        let (tx, rx) = mpsc::channel();

        let join = thread::spawn(move || unsafe {
            let tid = GetCurrentThreadId();
            let hmod = GetModuleHandleW(None).unwrap_or_default();
            let hinst = HINSTANCE(hmod.0);
            let cls_name = wide_nul(&format!("AgyFfiParityEditWnd_{tid}"));
            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(ffi_edit_wndproc),
                hInstance: hinst,
                lpszClassName: PCWSTR(cls_name.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let title_w = wide_nul(&title_owned);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(cls_name.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                90,
                90,
                460,
                220,
                None,
                None,
                hinst,
                None,
            )
            .expect("CreateWindowExW FFI parent");

            // Adjacent STATIC label "Message" immediately preceding EDIT control gives UIA3 name="Message", role="edit".
            let static_cls = wide_nul("STATIC");
            let label_txt = wide_nul("Message");
            let _lbl = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(static_cls.as_ptr()),
                PCWSTR(label_txt.as_ptr()),
                WS_CHILD | WS_VISIBLE,
                20,
                24,
                100,
                24,
                hwnd,
                HMENU(2001usize as *mut c_void),
                hinst,
                None,
            )
            .expect("CreateWindowExW STATIC");

            let edit_cls = wide_nul("EDIT");
            let empty_txt = wide_nul("");
            let _edit = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(edit_cls.as_ptr()),
                PCWSTR(empty_txt.as_ptr()),
                WS_CHILD
                    | WS_VISIBLE
                    | WS_BORDER
                    | WS_TABSTOP
                    | WINDOW_STYLE((ES_LEFT | ES_AUTOHSCROLL) as u32),
                20,
                54,
                380,
                32,
                hwnd,
                HMENU(2002usize as *mut c_void),
                hinst,
                None,
            )
            .expect("CreateWindowExW EDIT");

            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = tx.send(tid);

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                if msg.message == WM_CLOSE {
                    let _ = DestroyWindow(hwnd);
                } else {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        });

        let tid = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("spawn FfiEditWindow");
        thread::sleep(Duration::from_millis(120));
        Self {
            tid,
            pid,
            join: Some(join),
        }
    }
}

impl Drop for FfiEditWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.tid, WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

struct ScopedPipeServer {
    join: Option<JoinHandle<()>>,
}

impl ScopedPipeServer {
    /// Hosts a gap-free current-user Named Pipe server backed by `WinCoreService::new_for_current_desktop_testing`
    /// so UIA3 + WGC/GDI window probes execute through `agy_desktop.dll` even inside non-interactive CI desktops.
    fn start(pipe_name: &str) -> Self {
        let full_pipe_w = wide_nul(&format!(r"\\.\pipe\{pipe_name}"));
        let (ready_tx, ready_rx) = mpsc::channel();

        let join = thread::spawn(move || {
            let vision = Arc::new(VisionEngine::new());
            vision.clear_user_stopped();
            let hooks: Arc<dyn VisionHooks> = vision.clone();
            let core = WinCoreService::new_for_current_desktop_testing(hooks)
                .expect("WinCoreService::new_for_current_desktop_testing");

            let make_pipe = || -> HANDLE {
                let h = unsafe {
                    CreateNamedPipeW(
                        PCWSTR(full_pipe_w.as_ptr()),
                        PIPE_ACCESS_DUPLEX,
                        PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                        16,
                        65536,
                        65536,
                        0,
                        None,
                    )
                };
                assert_ne!(h, INVALID_HANDLE_VALUE, "CreateNamedPipeW failed");
                h
            };

            let mut current = make_pipe();
            ready_tx.send(()).unwrap();

            loop {
                unsafe {
                    let _ = ConnectNamedPipe(current, None);
                }
                let next = make_pipe();

                let mut line_bytes = Vec::with_capacity(512);
                let mut byte = [0u8; 1];
                loop {
                    let mut n = 0u32;
                    let ok = unsafe { ReadFile(current, Some(&mut byte), Some(&mut n), None) }.is_ok();
                    if !ok || n == 0 {
                        break;
                    }
                    if byte[0] == b'\n' {
                        break;
                    }
                    if byte[0] != b'\r' {
                        line_bytes.push(byte[0]);
                    }
                }

                let mut should_stop = false;
                if !line_bytes.is_empty() {
                    let req: Value = serde_json::from_slice(&line_bytes).unwrap_or(Value::Null);
                    let id = req.get("id").cloned().unwrap_or(json!(1));
                    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

                    let reply_val = if method == "shutdown" {
                        should_stop = true;
                        json!({ "id": id, "ok": true, "data": { "stopped": true } })
                    } else {
                        match core.dispatch(method, &params) {
                            Ok(data) => json!({ "id": id, "ok": true, "data": data }),
                            Err(err) => {
                                let mut eobj = Map::new();
                                eobj.insert("code".into(), Value::String(err.code));
                                eobj.insert("message".into(), Value::String(err.message));
                                if let Some(d) = err.details {
                                    eobj.insert("details".into(), d);
                                }
                                json!({ "id": id, "ok": false, "error": Value::Object(eobj) })
                            }
                        }
                    };

                    let mut out_line = serde_json::to_vec(&reply_val).unwrap();
                    out_line.push(b'\n');
                    let mut written = 0u32;
                    unsafe {
                        let _ = WriteFile(current, Some(&out_line), Some(&mut written), None);
                        let _ = FlushFileBuffers(current);
                    }
                }

                unsafe {
                    let _ = DisconnectNamedPipe(current);
                    let _ = CloseHandle(current);
                }

                if should_stop {
                    unsafe {
                        let _ = CloseHandle(next);
                    }
                    break;
                }
                current = next;
            }
        });

        ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("ScopedPipeServer ready");
        Self { join: Some(join) }
    }
}

impl Drop for ScopedPipeServer {
    fn drop(&mut self) {
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn verify_live_ui_and_batch_probes(dll: &Arc<LoadedAgyDll>, client: *mut AgyClientOpaque) {
    let title = format!("AGY FFI {}", &Uuid::new_v4().simple().to_string()[..10]);
    let fixture = FfiEditWindow::spawn(&title);

    // Probe 7a: window_wait outcome
    let opened = dll.request_pretty(
        client,
        "query",
        &json!({ "operation": "window_wait", "query": title, "timeout_ms": 5000 }),
    );
    assert_eq!(opened["ok"], true, "Probe 7a window_wait failed: {opened}");

    let window_id = opened["data"]["windows"]
        .as_array()
        .expect("windows array")
        .iter()
        .find(|w| w["pid"].as_u64() == Some(fixture.pid as u64))
        .and_then(|w| w["id"].as_str())
        .expect("matching fixture window_id")
        .to_string();

    // Probe 7: drives and verifies a real Unicode Vietnamese UI edit
    let found = dll.request_pretty(
        client,
        "find",
        &json!({ "window_id": window_id, "name": "Message", "role": "edit" }),
    );
    assert_eq!(found["ok"], true, "find edit failed: {found}");
    let reference = found["data"]["items"][0]["ref"]
        .as_str()
        .expect("edit ref")
        .to_string();

    let changed = dll.request_pretty(
        client,
        "act",
        &json!({
            "action": "set_value",
            "ref": reference,
            "text": "C ABI tiếng Việt",
            "expect": { "property": "value", "equals": "C ABI tiếng Việt" }
        }),
    );
    assert_eq!(changed["ok"], true, "Probe 7 set_value failed: {changed}");
    assert_eq!(changed["data"]["verification"], "passed");

    // Probe 11: real in-memory window capture returns valid PNG bytes
    let cap = dll.request_pretty(
        client,
        "capture",
        &json!({ "window_id": window_id, "max_dimension": 300 }),
    );
    assert_eq!(cap["ok"], true, "Probe 11 capture failed: {cap}");
    let png_bytes = BASE64
        .decode(cap["data"]["image"].as_str().expect("base64 image"))
        .expect("decode capture PNG");
    assert!(
        png_bytes.len() > 8 && &png_bytes[0..8] == b"\x89PNG\r\n\x1a\n",
        "Probe 11 expected PNG magic header"
    );

    // Probes 8 & 9: batch preflight rejects invalid later key without executing earlier mutation
    let bad_batch = serde_json::to_string(&json!({
        "commands": [
            { "method": "act", "params": { "action": "set_value", "ref": reference, "text": "must-not-write" } },
            { "method": "act", "params": { "action": "press_key", "ref": reference, "key": "NotAKey" } }
        ]
    }))
    .unwrap();
    let batch_raw = dll
        .raw_call(client, "batch", &bad_batch)
        .expect("Probe 8 batch call transport status == 0");
    let batch_json: Value = serde_json::from_str(&batch_raw).expect("parse batch reply");
    assert_eq!(
        batch_json["ok"], false,
        "Probe 9 batch preflight must reject invalid later key: {batch_json}"
    );

    // Probe 10: preserves refs across calls + pretty JSON, confirming "must-not-write" never ran
    let read_back = dll.request_pretty(
        client,
        "query",
        &json!({ "operation": "get", "ref": reference, "property": "value" }),
    );
    assert_eq!(read_back["ok"], true, "Probe 10 query get failed: {read_back}");
    assert_eq!(
        read_back["data"]["value"], "C ABI tiếng Việt",
        "Probe 10 value must remain intact after rejected batch"
    );
}

#[test]
fn ffi_cdylib_all_22_abi_and_live_daemon_probes() {
    let scope = Uuid::new_v4().simple().to_string();
    std::env::set_var("AGY_DESKTOP_TEST_SCOPE", &scope);

    let (dll_path, helper_path) = ensure_ffi_and_server_artifacts();
    let dll = Arc::new(LoadedAgyDll::load(&dll_path));

    let helper_w = wide_nul(&helper_path.to_string_lossy());
    let daemon_pipe = format!("agy-ffi-diff-{}", Uuid::new_v4().simple());
    let daemon_pipe_w = wide_nul(&daemon_pipe);

    unsafe {
        // Probe 1: rejects incompatible ABI version
        assert_eq!((dll.init)(999), 1, "Probe 1 incompatible ABI version");

        // Probe 2: create requires init
        let mut uninit_client: *mut AgyClientOpaque = ptr::null_mut();
        assert_eq!(
            (dll.create)(
                helper_w.as_ptr(),
                daemon_pipe_w.as_ptr(),
                &mut uninit_client
            ),
            1,
            "Probe 2 create before init must fail"
        );
        assert!(uninit_client.is_null());

        // Probe 3: init(1) + agy_client_create succeeds
        assert_eq!((dll.init)(1), 0, "agy_init(1)");
        let mut client: *mut AgyClientOpaque = ptr::null_mut();
        assert_eq!(
            (dll.create)(helper_w.as_ptr(), daemon_pipe_w.as_ptr(), &mut client),
            0,
            "Probe 3 agy_client_create"
        );
        assert!(!client.is_null());

        // Probe 4: rejects invalid method syntax
        assert_eq!(dll.raw_call(client, "bad\"method", "{}"), Err(1));

        // Probe 5: rejects malformed JSON before connecting
        assert_eq!(dll.raw_call(client, "system", "{invalid-json}"), Err(1));

        // Probe 5b: rejects non-object root
        assert_eq!(dll.raw_call(client, "system", "[1]"), Err(1));

        // Probe 5c: rejects nesting depth > 40 (outer object + 41 nested arrays = depth 42)
        let depth_42 = format!("{{\"a\":{}{}}}", "[".repeat(41), "]".repeat(41));
        assert_eq!(dll.raw_call(client, "system", &depth_42), Err(1));

        // Probe 5e: rejects method > 32 chars
        let long_method = "a".repeat(33);
        assert_eq!(dll.raw_call(client, &long_method, "{}"), Err(1));

        // Probe 5f: rejects uppercase method
        assert_eq!(dll.raw_call(client, "System", "{}"), Err(1));

        // Probe 5g: rejects relative helper path
        let rel_w = wide_nul("agy.exe");
        let mut c2: *mut AgyClientOpaque = ptr::null_mut();
        assert_eq!(
            (dll.create)(rel_w.as_ptr(), daemon_pipe_w.as_ptr(), &mut c2),
            1
        );
        assert!(c2.is_null());

        // Probe 5h: rejects bad pipe characters (`_`)
        let bad_pipe_w = wide_nul("bad_pipe");
        assert_eq!(
            (dll.create)(helper_w.as_ptr(), bad_pipe_w.as_ptr(), &mut c2),
            1
        );

        // Probe 5i: rejects quoted helper path
        let quoted_w = wide_nul(r#"C:\a"b.exe"#);
        assert_eq!(
            (dll.create)(quoted_w.as_ptr(), daemon_pipe_w.as_ptr(), &mut c2),
            1
        );

        // Probe 5d: accepts nesting depth == 40 (outer object + 39 nested arrays = depth 40)
        // Also auto-spawns `agy-computer-use.exe --daemon --pipe <daemon_pipe>`!
        let depth_40 = format!("{{\"a\":{}{}}}", "[".repeat(39), "]".repeat(39));
        let d40_res = dll.raw_call(client, "system", &depth_40);
        assert!(
            d40_res.is_ok(),
            "Probe 5d depth == 40 must pass client preflight and connect: {d40_res:?}"
        );

        // Probe 6: launches and calls the real Windows Pure-Rust engine daemon
        let status_reply = dll.request_pretty(client, "system", &json!({ "operation": "status" }));
        assert_eq!(status_reply["ok"], true, "Probe 6 status failed: {status_reply}");
        assert_eq!(status_reply["data"]["platform"], "windows");
        let engine_pid = status_reply["data"]["process_id"]
            .as_u64()
            .expect("daemon process_id") as u32;
        let is_interactive = status_reply["data"]["interactive_desktop"]
            .as_bool()
            .unwrap_or(false);

        if is_interactive {
            verify_live_ui_and_batch_probes(&dll, client);
        }

        // Probe 12: 4 concurrent calls on ONE `*mut AgyClientOpaque` serialize cleanly without mixing frames
        let client_addr = client as usize;
        let mut handles = Vec::with_capacity(4);
        for _ in 0..4 {
            let dll_c = Arc::clone(&dll);
            handles.push(thread::spawn(move || {
                let c = client_addr as *mut AgyClientOpaque;
                let r = dll_c.request_pretty(c, "system", &json!({ "operation": "control_status" }));
                assert_eq!(r["ok"], true, "concurrent control_status failed: {r}");
                assert!(r["data"].get("paused").is_some());
            }));
        }
        for h in handles {
            h.join().expect("concurrent caller thread panicked");
        }

        // Probe 12b: pretty multi-line JSON + C `isspace` vertical tab (`\x0B`) compaction accepted
        let vtab_json = "{\r\n\t\x0B\"operation\" : \"status\" ,\n\t\"diagnostic\" : false\x0B}\n";
        let vtab_raw = dll
            .raw_call(client, "system", vtab_json)
            .expect("Probe 12b vertical-tab compaction");
        let vtab_val: Value = serde_json::from_str(&vtab_raw).unwrap();
        assert_eq!(vtab_val["ok"], true);

        // Probe 13: acknowledges daemon shutdown
        let proc_handle = OpenProcess(PROCESS_SYNCHRONIZE, false, engine_pid).ok();
        let shut = dll.request_pretty(client, "shutdown", &json!({}));
        assert_eq!(shut["ok"], true, "Probe 13 shutdown failed: {shut}");
        assert_eq!(shut["data"]["stopped"], true);

        // Probe 14: spawned daemon process exits cleanly within 3000 ms
        if let Some(h) = proc_handle {
            let wait_rc = WaitForSingleObject(h, 3000);
            let _ = CloseHandle(h);
            assert_eq!(
                wait_rc, WAIT_OBJECT_0,
                "Probe 14 daemon PID {engine_pid} did not exit within 3s"
            );
        }

        (dll.destroy)(client);

        // When running inside a non-interactive CI/tool desktop (`is_interactive == false`),
        // also execute Probes 7a, 7, 8, 9, 10, 11 through `agy_desktop.dll` against an in-process
        // current-desktop pipe server so zero UI/capture/batch probes are ever skipped!
        if !is_interactive {
            let scoped_pipe = format!("agy-ffi-scoped-{}", Uuid::new_v4().simple());
            let _server = ScopedPipeServer::start(&scoped_pipe);
            let scoped_pipe_w = wide_nul(&scoped_pipe);
            let mut scoped_client: *mut AgyClientOpaque = ptr::null_mut();
            assert_eq!(
                (dll.create)(
                    helper_w.as_ptr(),
                    scoped_pipe_w.as_ptr(),
                    &mut scoped_client
                ),
                0
            );
            verify_live_ui_and_batch_probes(&dll, scoped_client);
            let _ = dll.request_pretty(scoped_client, "shutdown", &json!({}));
            (dll.destroy)(scoped_client);
        }
    }
}
