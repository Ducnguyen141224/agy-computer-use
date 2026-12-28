use agy_browser::{find_chrome_executable, find_edge_executable, BrowserController};
use agy_protocol::{
    tool_result, AgyResult, HostBridge, McpContentBlock, TaskContextStore, VisionHooks,
};
use agy_quickjs::{CancelToken, WorkflowBackend, WorkflowPool};
use agy_win_core::WinCoreService;
use agy_win_vision::{render_synthetic_text_bitmap, VisionEngine};
use serde_json::{json, Value};
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, StretchDIBits, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    PAINTSTRUCT, SRCCOPY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowLongPtrW, PostQuitMessage, PostThreadMessageW, RegisterClassW, SetForegroundWindow,
    SetWindowLongPtrW, ShowWindow, TranslateMessage, BS_PUSHBUTTON, CS_HREDRAW, CS_VREDRAW,
    GWLP_USERDATA, HMENU, MSG, SW_SHOW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND,
    WM_DESTROY, WM_PAINT, WNDCLASSW, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};
use windows_core::PCWSTR;

const BTN_APPLY_ID: usize = 1001;

struct TestGuiState {
    btn_clicks: Arc<AtomicUsize>,
    reflect_clicks: bool,
    ocr_bgra: Vec<u8>,
    ocr_w: i32,
    ocr_h: i32,
}

unsafe extern "system" fn parity_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            if id == BTN_APPLY_ID {
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TestGuiState;
                if !ptr.is_null() {
                    let count = (*ptr).btn_clicks.fetch_add(1, Ordering::SeqCst) + 1;
                    if (*ptr).reflect_clicks {
                        let title: Vec<u16> = format!("AGY Timing Fixture {count}\0")
                            .encode_utf16()
                            .collect();
                        let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowTextW(
                            hwnd,
                            PCWSTR(title.as_ptr()),
                        );
                    }
                }
            }
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TestGuiState;
            if !ptr.is_null() {
                let st = &*ptr;
                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: st.ocr_w,
                        biHeight: -st.ocr_h,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let _ = StretchDIBits(
                    hdc,
                    16,
                    90,
                    st.ocr_w,
                    st.ocr_h,
                    0,
                    0,
                    st.ocr_w,
                    st.ocr_h,
                    Some(st.ocr_bgra.as_ptr() as *const c_void),
                    &bmi,
                    DIB_RGB_COLORS,
                    SRCCOPY,
                );
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

struct LiveTestWindow {
    presses: Arc<AtomicUsize>,
    hwnd: isize,
    tid: u32,
    clicks: Arc<AtomicUsize>,
    join: Option<JoinHandle<()>>,
}

impl LiveTestWindow {
    fn spawn(title: &str) -> Self {
        let presses = Arc::new(AtomicUsize::new(0));
        let observed_presses = presses.clone();
        let clicks = Arc::new(AtomicUsize::new(0));
        let clicks_clone = Arc::clone(&clicks);
        let title_owned = title.to_string();
        let (tx, rx) = mpsc::channel();

        let join = thread::spawn(move || unsafe {
            let tid = windows::Win32::System::Threading::GetCurrentThreadId();
            let hmod = GetModuleHandleW(None).unwrap_or_default();
            let hinst = HINSTANCE(hmod.0);
            let cls_name = format!("AgyCrossCrateParityWnd_{tid}\0")
                .encode_utf16()
                .collect::<Vec<u16>>();
            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(parity_wndproc),
                hInstance: hinst,
                lpszClassName: PCWSTR(cls_name.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            // Render high-contrast synthetic OCR lines:
            // Line 1 has two adjacent words "Confirm Abort" (grouped into 1 phrase -> tests Tier-2 word sub-span!)
            // Line 2 has "Hybrid Canvas Token"
            let bmp = render_synthetic_text_bitmap(
                440,
                160,
                &[
                    ("Confirm Abort", 16, 18, 28, true),
                    ("Hybrid Canvas Token", 16, 86, 28, true),
                ],
            )
            .expect("synthetic OCR bitmap");

            let state = Box::new(TestGuiState {
                btn_clicks: clicks_clone,
                reflect_clicks: title_owned == "AGY Timing Fixture",
                ocr_bgra: bmp.bgra,
                ocr_w: bmp.width as i32,
                ocr_h: bmp.height as i32,
            });
            let state_ptr = Box::into_raw(state);

            let title_w: Vec<u16> = format!("{title_owned}\0").encode_utf16().collect();
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(cls_name.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                80,
                80,
                520,
                320,
                None,
                None,
                hinst,
                None,
            )
            .expect("CreateWindowExW main");

            let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);

            let btn_cls: Vec<u16> = "BUTTON\0".encode_utf16().collect();
            let btn_txt: Vec<u16> = "Apply Changes\0".encode_utf16().collect();
            let _btn = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(btn_cls.as_ptr()),
                PCWSTR(btn_txt.as_ptr()),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                20,
                20,
                180,
                44,
                hwnd,
                HMENU(BTN_APPLY_ID as *mut c_void),
                hinst,
                None,
            )
            .expect("CreateWindowExW button");

            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);

            let _ = tx.send((hwnd.0 as isize, tid));

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                use windows::Win32::UI::WindowsAndMessaging::{WM_LBUTTONDBLCLK, WM_LBUTTONDOWN};
                if matches!(msg.message, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK) {
                    observed_presses.fetch_add(1, Ordering::SeqCst);
                }
                if msg.message == WM_CLOSE {
                    let _ = DestroyWindow(hwnd);
                } else {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            let _ = Box::from_raw(state_ptr);
        });

        let (hwnd, tid) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("spawn test window");
        thread::sleep(Duration::from_millis(150));
        Self {
            presses,
            hwnd,
            tid,
            clicks,
            join: Some(join),
        }
    }
}

impl Drop for LiveTestWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.tid, WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

struct LiveCrossCrateWorkflowBackend {
    core: Arc<WinCoreService>,
    browser: Arc<BrowserController>,
    rt: tokio::runtime::Handle,
}

impl WorkflowBackend for LiveCrossCrateWorkflowBackend {
    fn is_browser_scoped(&self) -> bool {
        self.browser.scoped()
    }

    fn is_user_stopped(&self) -> bool {
        self.core.is_user_stopped()
    }

    fn desktop_request(
        &self,
        method: &str,
        params: &Value,
        _cancel: &CancelToken,
    ) -> AgyResult<Value> {
        self.core.dispatch(method, params)
    }

    fn browser_request(
        &self,
        tool_name: &str,
        params: &Value,
        _cancel: &CancelToken,
    ) -> AgyResult<Value> {
        let b = Arc::clone(&self.browser);
        let name = tool_name.to_string();
        let args = params.clone();
        self.rt
            .block_on(async move { b.request_result(&name, &args, None).await })
    }
}

static GUI_TEST_LOCK: Mutex<()> = Mutex::new(());

#[test]
#[ignore = "moves the physical cursor on an interactive Windows desktop"]
fn desktop_click_latency() {
    use std::time::Instant;
    let _guard = GUI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("AGY_DESKTOP_TEST_SCOPE", "f1e2d3c4b5a697887766554433221100");
    let vision = Arc::new(VisionEngine::new());
    let core = WinCoreService::new_for_current_desktop_testing(vision.clone()).unwrap();
    let fixture = LiveTestWindow::spawn("AGY Timing Fixture");
    let wins = core
        .dispatch("windows", &json!({"query":"AGY Timing Fixture"}))
        .unwrap();
    let id = wins["windows"][0]["id"].as_str().unwrap();
    core.dispatch("act", &json!({"action":"focus_window","window_id":id}))
        .unwrap();
    let lease = vision
        .overlay()
        .begin_lease(Some("AGY timing test".into()), false)
        .unwrap();
    let mut expected = 0;
    for (mode, count, runs) in [
        ("none", 1, 13),
        ("snapshot", 1, 13),
        ("none", 2, 3),
        ("none", 3, 3),
    ] {
        let mut samples = Vec::new();
        for i in 0..runs {
            let found = core
                .dispatch(
                    "find",
                    &json!({
                        "window_id":id,"role":"button","name":"Apply Changes"
                    }),
                )
                .unwrap();
            let button = found["items"][0]["ref"].as_str().unwrap();
            assert_eq!(
                unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() }.0
                    as isize,
                fixture.hwnd
            );
            let start = Instant::now();
            let result = core
                .dispatch(
                    "act",
                    &json!({
                        "action":"click","ref":button,"observe_after":mode,"count":count
                    }),
                )
                .unwrap();
            let elapsed = start.elapsed().as_secs_f64() * 1000.;
            assert_eq!(result["delivery"], "sent");
            if mode == "snapshot" {
                assert!(result["observation"].is_object(), "{result}");
            }
            expected += count;
            while fixture.clicks.load(Ordering::SeqCst) < expected
                && start.elapsed() < Duration::from_secs(2)
            {
                thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(fixture.clicks.load(Ordering::SeqCst), expected);
            assert_eq!(fixture.presses.load(Ordering::SeqCst), expected);
            if i > 0 {
                samples.push(elapsed);
            }
        }
        samples.sort_by(f64::total_cmp);
        let n = samples.len();
        eprintln!(
            "{mode} count={count}: n={n} median={:.2}ms max={:.2}ms",
            (samples[(n - 1) / 2] + samples[n / 2]) / 2.,
            samples[n - 1]
        );
    }
    vision.overlay().end_lease(&lease).unwrap();
    vision.shutdown();
}

#[test]
fn wincore_vision_incremental_cursor_config_merges_prior_profile() {
    let _gui_guard = GUI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("AGY_DESKTOP_TEST_SCOPE", "f1e2d3c4b5a697887766554433221100");
    let vision = Arc::new(VisionEngine::new());
    vision.clear_user_stopped();
    let hooks: Arc<dyn VisionHooks> = vision.clone();
    let core = WinCoreService::new_for_current_desktop_testing(hooks)
        .expect("WinCoreService::new_for_current_desktop_testing");

    let status = core
        .dispatch("system", &json!({ "operation": "status" }))
        .expect("system status");
    assert_eq!(status["accessibility"], "UIA3 (CUIAutomation8)");
    assert_eq!(status["ocr_available"], true);

    // Step A: configure size = 48, travel_min_ms = 80, travel_max_ms = 240
    let c1 = core
        .dispatch(
            "system",
            &json!({
                "operation": "cursor_config",
                "agent": "op1",
                "cursor": {
                    "size": 48,
                    "travel_min_ms": 80,
                    "travel_max_ms": 240
                }
            }),
        )
        .expect("cursor_config initial size=48");
    assert_eq!(c1["active_agent"], "op1");

    // Step B: update ONLY hotspot_x = 32, hotspot_y = 32 (omitting `size`, which stays 48)
    let c2 = core
        .dispatch(
            "system",
            &json!({
                "operation": "cursor_config",
                "agent": "op1",
                "cursor": {
                    "hotspot_x": 32,
                    "hotspot_y": 32
                }
            }),
        )
        .expect("cursor_config incremental hotspot=32 on prior size=48 must succeed");
    let prof = c2["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["agent"] == "op1")
        .expect("op1 profile");
    assert_eq!(prof["size"], 48);
    assert_eq!(prof["hotspot_x"], 32);

    // Step C: update ONLY travel_max_ms = 300 (omitting travel_min_ms, which stays 80)
    let c3 = core
        .dispatch(
            "system",
            &json!({
                "operation": "cursor_config",
                "agent": "op1",
                "cursor": {
                    "travel_max_ms": 300
                }
            }),
        )
        .expect(
            "cursor_config incremental travel_max_ms=300 on prior travel_min_ms=80 must succeed",
        );
    let prof3 = c3["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["agent"] == "op1")
        .unwrap();
    assert_eq!(prof3["travel_min_ms"], 80);
    assert_eq!(prof3["travel_max_ms"], 300);

    let _ = core.dispatch(
        "system",
        &json!({ "operation": "cursor_remove", "agent": "op1" }),
    );
    vision.shutdown();
}

#[test]
fn wincore_vision_som_click_mark_clicks_actual_control_not_origin() {
    struct TracingVisionHooks {
        inner: Arc<VisionEngine>,
        resolve_mark_calls: AtomicUsize,
    }
    impl VisionHooks for TracingVisionHooks {
        fn capture_window(&self, hwnd: isize, window_id: &str, params: &Value) -> AgyResult<Value> {
            self.inner.capture_window(hwnd, window_id, params)
        }
        fn capture_display(&self, display_id: &str, params: &Value) -> AgyResult<Value> {
            self.inner.capture_display(display_id, params)
        }
        fn ocr_png(
            &self,
            png_bytes: &[u8],
            language: Option<&str>,
            timeout_ms: u32,
        ) -> AgyResult<Value> {
            self.inner.ocr_png(png_bytes, language, timeout_ms)
        }
        fn ocr_window(&self, hwnd: isize, window_id: &str, params: &Value) -> AgyResult<Value> {
            self.inner.ocr_window(hwnd, window_id, params)
        }
        fn presentation_request(&self, params: &Value) -> AgyResult<Value> {
            self.inner.presentation_request(params)
        }
        fn control_request(&self, operation: &str, params: &Value) -> AgyResult<Value> {
            if operation == "resolve_capture" && params.get("mark").is_some() {
                self.resolve_mark_calls.fetch_add(1, Ordering::SeqCst);
            }
            self.inner.control_request(operation, params)
        }
        fn is_user_stopped(&self) -> bool {
            self.inner.is_user_stopped()
        }
        fn clear_user_stopped(&self) {
            self.inner.clear_user_stopped();
        }
        fn owns_overlay_window(&self, hwnd: isize) -> bool {
            self.inner.owns_overlay_window(hwnd)
        }
    }

    let _gui_guard = GUI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("AGY_DESKTOP_TEST_SCOPE", "f1e2d3c4b5a697887766554433221100");
    let vision = Arc::new(VisionEngine::new());
    vision.clear_user_stopped();
    let tracing = Arc::new(TracingVisionHooks {
        inner: Arc::clone(&vision),
        resolve_mark_calls: AtomicUsize::new(0),
    });
    let hooks: Arc<dyn VisionHooks> = tracing.clone();
    let core = WinCoreService::new_for_current_desktop_testing(hooks)
        .expect("WinCoreService::new_for_current_desktop_testing");

    let title = "AGY CrossCrate SoM Parity Window";
    let test_win = LiveTestWindow::spawn(title);
    assert_ne!(test_win.hwnd, 0);

    let wins = core
        .dispatch("windows", &json!({ "query": "CrossCrate SoM Parity" }))
        .expect("list windows");
    let win_id = wins["windows"][0]["id"]
        .as_str()
        .expect("found test window_id")
        .to_string();

    let _ = core.dispatch(
        "system",
        &json!({ "operation": "focus_window", "window_id": win_id }),
    );
    let has_fg = unsafe {
        !windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow()
            .0
            .is_null()
    };

    let cap = core
        .dispatch(
            "capture",
            &json!({
                "window_id": win_id,
                "annotate": true,
                "include_ocr": true
            }),
        )
        .expect("annotated capture");
    let cap_id = cap["capture_id"].as_str().expect("capture_id").to_string();
    let marks = cap["marks"].as_array().expect("marks array");
    let btn_mark = marks
        .iter()
        .find(|m| m["role"] == "button" && m["name"] == "Apply Changes")
        .expect("Apply Changes UIA mark in annotated capture");
    let mark_num = btn_mark["mark"].as_i64().unwrap();
    assert!(btn_mark.get("screen_bounds").is_none());

    // Also verify hybrid OCR mark exists in annotated capture
    assert!(
        marks.iter().any(|m| m["role"] == "ocr_text" && m["source"] == "ocr"),
        "hybrid annotated capture with include_ocr=true must include ocr_text marks"
    );

    let click_attempt = core.dispatch(
        "act",
        &json!({
            "action": "click_mark",
            "window_id": win_id,
            "capture_id": cap_id,
            "mark": mark_num
        }),
    );

    // Must resolve mark coordinates from VisionEngine (`resolve_capture` with `mark`) rather than
    // parsing `public_marks` (which lacks `bounds` -> `(0, 0)` screen coordinates)!
    assert!(
        tracing.resolve_mark_calls.load(Ordering::SeqCst) >= 1,
        "click_mark must query VisionHooks::control_request(\"resolve_capture\", {{\"mark\": ...}}) to get real screen_x/screen_y instead of (0,0) from compact public_marks"
    );

    if has_fg {
        let click_res = click_attempt.expect("click_mark on annotated capture must succeed");
        assert_eq!(click_res["delivery"], "sent");
        thread::sleep(Duration::from_millis(80));
        assert_eq!(
            test_win.clicks.load(Ordering::SeqCst),
            1,
            "click_mark must click the Apply Changes button (not (0,0))"
        );

        let reuse_err = core
            .dispatch(
                "act",
                &json!({
                    "action": "click_mark",
                    "window_id": win_id,
                    "capture_id": cap_id,
                    "mark": mark_num
                }),
            )
            .expect_err("reusing consumed capture_id must fail");
        assert_eq!(reuse_err.code, "STALE_CAPTURE");
    }

    let _ = core.dispatch("system", &json!({ "operation": "control_end" }));
    vision.shutdown();
}

#[test]
fn wincore_vision_hybrid_capture_and_word_subspan_ocr_parity() {
    let _gui_guard = GUI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("AGY_DESKTOP_TEST_SCOPE", "f1e2d3c4b5a697887766554433221100");
    let vision = Arc::new(VisionEngine::new());
    vision.clear_user_stopped();
    let hooks: Arc<dyn VisionHooks> = vision.clone();
    let core = WinCoreService::new_for_current_desktop_testing(hooks)
        .expect("WinCoreService::new_for_current_desktop_testing");

    let title = "AGY CrossCrate OCR Parity Window";
    let test_win = LiveTestWindow::spawn(title);
    assert_ne!(test_win.hwnd, 0);

    let wins = core
        .dispatch("windows", &json!({ "query": "CrossCrate OCR Parity" }))
        .expect("list windows");
    let win_id = wins["windows"][0]["id"]
        .as_str()
        .expect("found test window_id")
        .to_string();

    // 1. `read { operation: "ocr" }` (default `mode: "auto"`) preserves clean public JSON (no leaked `phrases`)
    let ocr_read = core
        .dispatch(
            "read",
            &json!({
                "operation": "ocr",
                "window_id": win_id
            }),
        )
        .expect("read ocr default auto mode");
    assert_eq!(ocr_read["image_count"], 0);
    assert!(ocr_read.get("image").is_none());
    assert!(
        ocr_read.get("phrases").is_none(),
        "public read ocr JSON must not leak internal phrases array"
    );

    // 2. `query { operation: "text_wait", source: "ocr", exact: true, text: "Confirm" }` runs in RAM (no foreground required)
    // and MUST match Tier-2 single-word sub-span "Confirm" inside "Confirm Abort" phrase!
    let ocr_wait = core
        .dispatch(
            "query",
            &json!({
                "operation": "text_wait",
                "source": "ocr",
                "window_id": win_id,
                "text": "Confirm",
                "exact": true,
                "timeout_ms": 1200
            }),
        )
        .expect("query text_wait source=ocr exact word sub-span");
    assert_eq!(
        ocr_wait["verification"], "passed",
        "Tier-2 word sub-span 'Confirm' inside 'Confirm Abort' must match in OCR query/cache: {ocr_wait}"
    );

    let _ = core.dispatch(
        "system",
        &json!({ "operation": "focus_window", "window_id": win_id }),
    );
    let has_fg = unsafe {
        !windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow()
            .0
            .is_null()
    };
    if has_fg {
        let cap2 = core
            .dispatch(
                "capture",
                &json!({
                    "window_id": win_id,
                    "annotate": true,
                    "include_ocr": true
                }),
            )
            .expect("hybrid capture");
        let cap2_id = cap2["capture_id"].as_str().unwrap().to_string();
        let hybrid_ocr_click = core
            .dispatch(
                "act",
                &json!({
                    "action": "click_ocr",
                    "window_id": win_id,
                    "capture_id": cap2_id,
                    "text": "Hybrid Canvas Token",
                    "exact": true
                }),
            )
            .expect("click_ocr using hybrid capture_id must resolve from VisionEngine");
        assert_eq!(hybrid_ocr_click["delivery"], "sent");

        let ocr_cap_id = ocr_read["capture_id"].as_str().unwrap().to_string();
        let word_subspan_click = core
            .dispatch(
                "act",
                &json!({
                    "action": "click_ocr",
                    "window_id": win_id,
                    "capture_id": ocr_cap_id,
                    "text": "Confirm",
                    "exact": true
                }),
            )
            .expect(
                "click_ocr exact single-word sub-span 'Confirm' inside 'Confirm Abort' phrase must succeed",
            );
        assert_eq!(word_subspan_click["delivery"], "sent");
    }

    let _ = core.dispatch("system", &json!({ "operation": "control_end" }));
    vision.shutdown();
}

#[tokio::test]
async fn browser_wincore_vision_quickjs_full_pipeline_parity() {
    let _gui_guard = GUI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if find_chrome_executable().is_none() && find_edge_executable().is_none() {
        return;
    }
    std::env::set_var("AGY_DESKTOP_TEST_SCOPE", "f1e2d3c4b5a697887766554433221100");

    // Serve a deterministic local HTTP test page with canvas text (for OCR!), an editable input, and a status div
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind http");
    let port = listener.local_addr().unwrap().port();
    let server_task = tokio::spawn(async move {
        let html = r#"<!doctype html>
<html>
<head><meta charset="utf-8"><title>AGY Pipeline Test</title></head>
<body style="margin:24px;font-family:Segoe UI,Arial,sans-serif;background:#fff;color:#000">
  <canvas id="cv" width="420" height="90" style="border:1px solid #ccc;display:block"></canvas>
  <input id="editor" aria-label="Message Editor" type="text" value="" style="margin-top:16px;width:300px;padding:6px" />
  <div id="status" style="margin-top:12px">idle</div>
  <script>
    const cv = document.getElementById('cv');
    const ctx = cv.getContext('2d');
    ctx.fillStyle = '#ffffff';
    ctx.fillRect(0, 0, 420, 90);
    ctx.fillStyle = '#000000';
    ctx.font = 'bold 28px Segoe UI, Arial';
    ctx.fillText('Deploy Production', 24, 56);
    cv.addEventListener('click', () => {
      document.getElementById('status').textContent = 'canvas_clicked';
    });
    document.getElementById('editor').addEventListener('paste', (e) => {
      const txt = e.clipboardData.getData('text/plain');
      e.preventDefault();
      e.target.value = 'PASTED:' + txt;
    });
  </script>
</body>
</html>"#;
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    html.len(),
                    html
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let vision = Arc::new(VisionEngine::new());
    vision.clear_user_stopped();
    let core = Arc::new(
        WinCoreService::new_for_current_desktop_testing(vision.clone() as Arc<dyn VisionHooks>)
            .expect("WinCoreService"),
    );
    let bridge: Arc<dyn HostBridge> = core.clone();
    let browser = Arc::new(BrowserController::with_options(bridge, false));

    let browser_channel = if find_chrome_executable().is_some() {
        "chrome"
    } else {
        "msedge"
    };

    // Seed real Windows OS clipboard with sentinel text to prove `browser_act { action: "paste" }` NEVER touches OS clipboard!
    let sentinel = "OS_CLIPBOARD_MUST_STAY_UNTOUCHED_9912";
    let _ = core
        .dispatch(
            "system",
            &json!({ "operation": "clipboard_set", "text": sentinel }),
        )
        .expect("seed clipboard");

    // Start isolated headless browser session
    let started = browser
        .request_result(
            "browser_session",
            &json!({
                "operation": "start",
                "connection": "isolated",
                "browser": browser_channel,
                "headless": true
            }),
            None,
        )
        .await
        .expect("browser_session start");
    assert_eq!(started["active"], true);

    let tab = browser
        .request_result(
            "browser_tabs",
            &json!({
                "operation": "new",
                "url": format!("http://127.0.0.1:{port}/")
            }),
            None,
        )
        .await
        .expect("browser_tabs new");
    let tab_id = tab["tab_id"].as_str().unwrap().to_string();

    // 1. Live `browser_read { operation: "ocr" }` -> `WinCoreService` -> `VisionEngine::ocr_png` (`Windows.Media.Ocr`)!
    let ocr_res = browser
        .request_result(
            "browser_read",
            &json!({
                "operation": "ocr",
                "tab_id": tab_id
            }),
            None,
        )
        .await
        .expect("browser_read ocr via WinCoreService + VisionEngine");
    assert_eq!(ocr_res["source"], "windows_ocr");
    assert_eq!(ocr_res["image_count"], 0);
    assert!(ocr_res["text"]
        .as_str()
        .unwrap_or("")
        .contains("Deploy Production"));
    let bcap_id = ocr_res["capture_id"].as_str().unwrap().to_string();

    // Click the HTML5 `<canvas>` text via `browser_act { action: "click_ocr", capture_id }`!
    let click_ocr = browser
        .request_result(
            "browser_act",
            &json!({
                "action": "click_ocr",
                "tab_id": tab_id,
                "capture_id": bcap_id,
                "text": "Deploy Production",
                "exact": false
            }),
            None,
        )
        .await
        .expect("browser_act click_ocr on canvas");
    assert_eq!(click_ocr["delivery"], "sent");

    let wait_canvas = browser
        .request_result(
            "browser_wait",
            &json!({
                "tab_id": tab_id,
                "condition": "text",
                "locator": { "selector": "#status" },
                "equals": "canvas_clicked",
                "timeout_ms": 3000
            }),
            None,
        )
        .await
        .expect("browser_wait canvas_clicked");
    assert_eq!(wait_canvas["verification"], "passed");

    // 2. Zero-clipboard virtual `ClipboardEvent` paste leaves OS clipboard 100% untouched
    let _ = browser
        .request_result(
            "browser_act",
            &json!({
                "tab_id": tab_id,
                "action": "paste",
                "locator": { "role": "textbox", "name": "Message Editor" },
                "text": "Xin chào Rust CDP"
            }),
            None,
        )
        .await
        .expect("browser_act virtual paste");

    let wait_val = browser
        .request_result(
            "browser_wait",
            &json!({
                "tab_id": tab_id,
                "condition": "value",
                "locator": { "role": "textbox", "name": "Message Editor" },
                "equals": "PASTED:Xin chào Rust CDP",
                "timeout_ms": 2000
            }),
            None,
        )
        .await
        .expect("browser_wait pasted value");
    assert_eq!(wait_val["verification"], "passed");

    let clip_after = core
        .dispatch("system", &json!({ "operation": "clipboard_get" }))
        .expect("clipboard_get after browser paste");
    assert_eq!(
        clip_after["text"], sentinel,
        "browser virtual ClipboardEvent paste must never overwrite Windows OS clipboard"
    );

    // 3. `browser_capture { annotate: true }` -> `tool_result` strips base64 `image` from JSON text & emits 1 MCP image block
    let bcap = browser
        .request_result(
            "browser_capture",
            &json!({
                "tab_id": tab_id,
                "annotate": true,
                "include_ocr": true
            }),
            None,
        )
        .await
        .expect("browser_capture annotate+ocr");
    let mcp_cap = tool_result(&Ok(bcap));
    assert!(!mcp_cap.is_error);
    assert_eq!(mcp_cap.content.len(), 2);
    match (&mcp_cap.content[0], &mcp_cap.content[1]) {
        (McpContentBlock::Text { text }, McpContentBlock::Image { data, mime_type }) => {
            let parsed_json: Value = serde_json::from_str(text).unwrap();
            assert!(
                parsed_json.get("image").is_none(),
                "base64 image must be stripped from MCP text JSON"
            );
            assert_eq!(mime_type, "image/png");
            assert!(data.len() > 100);
        }
        other => panic!("expected (Text, Image) content blocks, got {other:?}"),
    }

    // 4. `WorkflowPool` (`desktop_run`) driving live `BrowserController` + `WinCoreService`:
    // Even if guest QuickJS `try { browser.wait(...) } catch (e) {}` swallows a `verification: "failed"` timeout,
    // the QuickJS host halt latch MUST immediately abort subsequent steps and return `verification: "failed"` -> `isError: true`!
    let pool = Arc::new(WorkflowPool::new());
    let contexts = Arc::new(Mutex::new(TaskContextStore::new()));
    let wf_backend = Arc::new(LiveCrossCrateWorkflowBackend {
        core: Arc::clone(&core),
        browser: Arc::clone(&browser),
        rt: tokio::runtime::Handle::current(),
    });
    let tab_for_wf = tab_id.clone();

    let wf_val = tokio::task::spawn_blocking(move || {
        let script = format!(
            "try {{ browser.wait({{ tab_id: '{tab_for_wf}', condition: 'text', locator: {{ selector: '#status' }}, equals: 'NEVER_HAPPENS_VALUE', timeout_ms: 150 }}); }} catch (err) {{}} browser.act({{ tab_id: '{tab_for_wf}', action: 'fill', locator: {{ selector: '#editor' }}, text: 'SHOULD_NEVER_FILL_AFTER_CAUGHT_FAILURE' }}); return {{ bypassed: true }};"
        );
        pool.execute_desktop_run(
            &json!({ "code": script }),
            wf_backend,
            contexts,
            None,
        )
    })
    .await
    .expect("spawn_blocking workflow")
    .expect("workflow returns structured failed outcome");

    assert_eq!(wf_val["execution_status"], "failed");
    assert_eq!(wf_val["verification"], "failed");
    let mcp_wf = tool_result(&Ok(wf_val));
    assert!(
        mcp_wf.is_error,
        "verification: failed must set MCP isError: true"
    );

    // Confirm editor value was NOT mutated by the post-catch step
    let check_unedited = browser
        .request_result(
            "browser_wait",
            &json!({
                "tab_id": tab_id,
                "condition": "value",
                "locator": { "selector": "#editor" },
                "equals": "PASTED:Xin chào Rust CDP",
                "timeout_ms": 1000
            }),
            None,
        )
        .await
        .expect("editor value unchanged");
    assert_eq!(check_unedited["verification"], "passed");

    browser.shutdown().await;
    server_task.abort();
    vision.shutdown();
}
