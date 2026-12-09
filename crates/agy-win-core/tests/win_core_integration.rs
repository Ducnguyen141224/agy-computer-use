use agy_protocol::{encode_png, PngImage};
use agy_win_core::clipboard::{
    paste_with_saved_clipboard, read_clipboard_text, restore_clipboard_snapshot,
    save_clipboard_snapshot, write_clipboard_text,
};
use agy_win_core::{
    build_cf_html_payload, extended_frame_bounds, fold_search_text, format_owned_popup_tree,
    format_ui_tree, interactive_desktop, is_control_mutation, list_displays, match_ocr_targets,
    matches_loose, normalize_role, page_overlap, AgyResult, HostBridge, ItemBounds, OcrPhraseItem,
    OcrWordItem, UiItem, VisionHooks, WinCoreService, WinRect,
};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex, Once};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::{
    CloseClipboard, GetClipboardData, OpenClipboard, RegisterClipboardFormatW,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, PostMessageW,
    RegisterClassW, SetWindowTextW, ShowWindow, TranslateMessage, BS_AUTOCHECKBOX, BS_PUSHBUTTON,
    ES_AUTOHSCROLL, HMENU, MSG, SW_SHOWNOACTIVATE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE,
    WM_COMMAND, WM_DESTROY, WNDCLASSW, WS_BORDER, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_TABSTOP,
    WS_VISIBLE,
};

static INIT_TEST_SCOPE: Once = Once::new();
static SERIAL_LIVE_LOCK: Mutex<()> = Mutex::new(());

fn ensure_isolated_test_scope() {
    INIT_TEST_SCOPE.call_once(|| {
        // 32-char hex test scope isolates `Local\AgyComputerUse.Input.<SID>.test.<hex>`
        // from any live AGY MCP daemon running on the host machine.
        // SAFETY: Called once inside `Once::call_once` before spawning `WinCoreService` threads.
        unsafe {
            std::env::set_var("AGY_DESKTOP_TEST_SCOPE", "7f4a9c2e8b1d6035a4e2f91c803b7d5e");
        }
    });
}

fn wide_z(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn make_rgba_png(width: u32, height: u32) -> Vec<u8> {
    let mut pixels = vec![0u8; (width as usize) * (height as usize) * 4];
    for (i, px) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        px[0] = (i & 0xFF) as u8;
        px[1] = 0xA8;
        px[2] = 0xFF;
        px[3] = 0xFF;
    }
    let img = PngImage {
        width,
        height,
        color_type: 6,
        bpp: 4,
        pixels,
    };
    encode_png(&img).expect("encode_png")
}

struct MockVisionHooks {
    stopped: AtomicBool,
    tiny_png_b64: String,
}

impl MockVisionHooks {
    fn new() -> Self {
        let png = make_rgba_png(24, 24);
        let b64 = BASE64.encode(&png);
        Self {
            stopped: AtomicBool::new(false),
            tiny_png_b64: b64,
        }
    }

    fn set_stopped(&self, val: bool) {
        self.stopped.store(val, Ordering::SeqCst);
    }
}

impl VisionHooks for MockVisionHooks {
    fn capture_window(&self, _hwnd: isize, window_id: &str, params: &Value) -> AgyResult<Value> {
        let marks = params
            .get("uia_controls")
            .cloned()
            .unwrap_or_else(|| json!([]));
        Ok(json!({
            "capture_id": "cap-mock-1",
            "window_id": window_id,
            "image": self.tiny_png_b64,
            "width": 24,
            "height": 24,
            "marks": marks,
            "capture_method": "mock_wgc"
        }))
    }

    fn capture_display(&self, display_id: &str, _params: &Value) -> AgyResult<Value> {
        Ok(json!({
            "capture_id": "cap-disp-1",
            "display_id": display_id,
            "image": self.tiny_png_b64,
            "width": 24,
            "height": 24,
            "capture_method": "mock_display"
        }))
    }

    fn ocr_png(&self, _png: &[u8], language: Option<&str>, _timeout_ms: u32) -> AgyResult<Value> {
        Ok(json!({
            "source": "windows_ocr",
            "language": language.unwrap_or("vi"),
            "text": "Tìm kiếm hồ sơ\nLưu thay đổi",
            "line_count": 2,
            "complete": true
        }))
    }

    fn ocr_window(&self, _hwnd: isize, window_id: &str, params: &Value) -> AgyResult<Value> {
        let lang = params
            .get("language")
            .and_then(Value::as_str)
            .unwrap_or("vi");
        Ok(json!({
            "window_id": window_id,
            "source": "windows_ocr",
            "language": lang,
            "text": "Tìm kiếm hồ sơ\nLưu thay đổi",
            "line_count": 2,
            "complete": true
        }))
    }

    fn presentation_request(&self, params: &Value) -> AgyResult<Value> {
        let op = params
            .get("operation")
            .and_then(Value::as_str)
            .unwrap_or("status");
        if matches!(op, "begin" | "begin_desktop") {
            Ok(json!({ "active": true, "token": "mock-pres-1" }))
        } else {
            Ok(json!({ "active": false }))
        }
    }

    fn control_request(&self, operation: &str, _params: &Value) -> AgyResult<Value> {
        match operation {
            "control_stop" => {
                self.set_stopped(true);
            }
            "control_resume" => {
                self.set_stopped(false);
            }
            "capabilities" => {
                return Ok(json!({
                    "ocr_languages": ["en-US", "vi-VN"],
                    "window_capture": true
                }));
            }
            _ => {}
        }
        let paused = self.is_user_stopped();
        Ok(json!({
            "paused": paused,
            "stop_reason": if paused { Value::String("escape".to_string()) } else { Value::Null },
            "active": false,
            "armed": false,
            "task_active": false,
            "escape_to_stop": true
        }))
    }

    fn is_user_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    fn clear_user_stopped(&self) {
        self.set_stopped(false);
    }

    fn owns_overlay_window(&self, _hwnd: isize) -> bool {
        false
    }
}

#[test]
fn test_vietnamese_diacritic_folding_and_role_normalization() {
    assert_eq!(fold_search_text("  Đóng   Cửa\nSổ  "), "dong cua so");
    assert_eq!(
        fold_search_text("Đăng nhập Hệ Thống Quản Trị"),
        "dang nhap he thong quan tri"
    );
    let nfc = "Tiếng Việt — Nguyễn Đức";
    let nfd = "Ti\u{0065}\u{0302}\u{0301}ng Vi\u{0065}\u{0323}\u{0302}t — Nguy\u{0065}\u{0302}\u{0303}n \u{0110}\u{01B0}\u{0301}c";
    assert_eq!(fold_search_text(nfc), "tieng viet — nguyen duc");
    assert_eq!(fold_search_text(nfc), fold_search_text(nfd));

    assert!(matches_loose("Đăng nhập Hệ Thống", "dang nhap"));
    assert!(matches_loose("Đăng nhập Hệ Thống", "HỆ THỐNG"));
    assert!(matches_loose("Hồ sơ & Báo cáo tài chính", "bao cao"));
    assert!(!matches_loose("Đăng nhập", "dang xuat"));

    assert_eq!(normalize_role("check_box"), "checkbox");
    assert_eq!(normalize_role("textbox"), "edit");
    assert_eq!(normalize_role("input"), "edit");
    assert_eq!(normalize_role("dropdown"), "combobox");
    assert_eq!(normalize_role("combo_box"), "combobox");
    assert_eq!(normalize_role("radio_button"), "radiobutton");
    assert_eq!(normalize_role("link"), "hyperlink");
}

#[test]
fn test_cf_html_payload_utf8_byte_offsets() {
    let fragment = "<p>Xin chào <b>Việt Nam</b> — Đặng Văn Ngữ 🚀</p>";
    let payload = build_cf_html_payload(fragment);
    assert_eq!(
        *payload.last().expect("non-empty CF_HTML"),
        0u8,
        "CF_HTML payload must end with trailing NUL byte"
    );

    let without_nul = &payload[..payload.len() - 1];
    let as_str = std::str::from_utf8(without_nul).expect("valid UTF-8 CF_HTML");
    assert!(as_str.starts_with("Version:0.9\r\n"));

    let parse_offset = |label: &str| -> usize {
        let prefix = format!("{label}:");
        let start = as_str.find(&prefix).expect("offset header present") + prefix.len();
        as_str[start..start + 10]
            .parse::<usize>()
            .expect("10-digit decimal offset")
    };

    let start_html = parse_offset("StartHTML");
    let end_html = parse_offset("EndHTML");
    let start_frag = parse_offset("StartFragment");
    let end_frag = parse_offset("EndFragment");

    assert_eq!(end_html, without_nul.len());
    let html_slice = std::str::from_utf8(&without_nul[start_html..end_html]).expect("html slice");
    assert!(html_slice.starts_with("<html><body><!--StartFragment-->"));
    assert!(html_slice.ends_with("<!--EndFragment--></body></html>"));

    let frag_slice =
        std::str::from_utf8(&without_nul[start_frag..end_frag]).expect("fragment slice");
    assert_eq!(frag_slice, fragment);
}

#[test]
fn test_ocr_phrase_target_matching_exact_and_vietnamese_diacritics() {
    let mk_word = |text: &str, x: i32, y: i32, w: i32, h: i32| OcrWordItem {
        text: text.to_string(),
        screen_bounds: WinRect::from_xywh(x, y, w, h),
        screen_x: x + w / 2,
        screen_y: y + h / 2,
    };

    let lines = vec![
        OcrPhraseItem {
            index: 1,
            text: "Cancel   Save Changes   Don't Save".to_string(),
            screen_bounds: WinRect::from_xywh(10, 20, 360, 28),
            screen_x: 190,
            screen_y: 34,
            words: vec![
                mk_word("Cancel", 10, 20, 60, 28),
                mk_word("Save", 110, 20, 44, 28),
                mk_word("Changes", 160, 20, 76, 28),
                mk_word("Don't", 270, 20, 48, 28),
                mk_word("Save", 324, 20, 46, 28),
            ],
        },
        OcrPhraseItem {
            index: 2,
            text: "Lưu thay đổi hệ thống".to_string(),
            screen_bounds: WinRect::from_xywh(10, 65, 220, 26),
            screen_x: 120,
            screen_y: 78,
            words: vec![
                mk_word("Lưu", 10, 65, 40, 26),
                mk_word("thay", 55, 65, 42, 26),
                mk_word("đổi", 102, 65, 36, 26),
                mk_word("hệ", 145, 65, 30, 26),
                mk_word("thống", 180, 65, 50, 26),
            ],
        },
        OcrPhraseItem {
            index: 3,
            text: "Don't Save".to_string(),
            screen_bounds: WinRect::from_xywh(10, 110, 100, 26),
            screen_x: 60,
            screen_y: 123,
            words: vec![
                mk_word("Don't", 10, 110, 48, 26),
                mk_word("Save", 62, 110, 48, 26),
            ],
        },
    ];

    // Minimal word-span bounding box for "Save Changes" -> union of "Save" (x=110..154) and "Changes" (x=160..236)
    let span = match_ocr_targets(&lines, "Save Changes", false);
    assert_eq!(span.len(), 1);
    assert_eq!(span[0].text, "Save Changes");
    assert_eq!(span[0].screen_bounds.left, 110);
    assert_eq!(span[0].screen_bounds.width(), 236 - 110);

    // exact=true must NOT match "Save" inside "Don't Save"
    let dont_save_only = vec![lines[2].clone()];
    let exact_save = match_ocr_targets(&dont_save_only, "Save", true);
    assert!(exact_save.is_empty());

    // exact=true Tier-2 word sub-span matches non-negated word "Confirm" inside "Confirm Abort"
    let confirm_abort = vec![OcrPhraseItem {
        index: 1,
        text: "Confirm Abort".to_string(),
        screen_bounds: WinRect::from_xywh(16, 18, 180, 28),
        screen_x: 106,
        screen_y: 32,
        words: vec![
            mk_word("Confirm", 16, 18, 86, 28),
            mk_word("Abort", 112, 18, 84, 28),
        ],
    }];
    let tier2 = match_ocr_targets(&confirm_abort, "Confirm", true);
    assert_eq!(tier2.len(), 1);
    assert_eq!(tier2[0].text, "Confirm");
    assert_eq!(tier2[0].screen_bounds.left, 16);
    assert_eq!(tier2[0].screen_bounds.width(), 86);

    // exact=true matches full line "Don't Save"
    let exact_dont_save = match_ocr_targets(&lines, "Don't Save", true);
    assert_eq!(exact_dont_save.len(), 1);
    assert_eq!(exact_dont_save[0].text, "Don't Save");

    // Diacritic-insensitive phrase match on Vietnamese OCR line ("luu thay doi" -> "Lưu thay đổi")
    let vn = match_ocr_targets(&lines, "luu thay doi", false);
    assert_eq!(vn.len(), 1);
    assert_eq!(vn[0].text, "Lưu thay đổi");
    assert_eq!(vn[0].screen_bounds.left, 10);
    assert_eq!(vn[0].screen_bounds.width(), 138 - 10);
}

#[test]
fn test_kmp_page_overlap_and_compact_tree_formatting() {
    let prev: Vec<String> = ["Line 1", "Line 2", "Line 3", "Line 4"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let curr: Vec<String> = ["Line 3", "Line 4", "Line 5", "Line 6"]
        .into_iter()
        .map(str::to_string)
        .collect();
    assert_eq!(page_overlap(&prev, &curr), 2);

    let disjoint: Vec<String> = ["Line 7", "Line 8"]
        .into_iter()
        .map(str::to_string)
        .collect();
    assert_eq!(page_overlap(&prev, &disjoint), 0);

    let items = vec![
        UiItem {
            reference: "@e1".to_string(),
            role: "button".to_string(),
            name: "Tìm kiếm".to_string(),
            context: None,
            value: None,
            enabled: None,
            offscreen: None,
            password: None,
            checked: None,
            selected: None,
            expanded: None,
            more: None,
            bounds: Some(ItemBounds {
                x: 12,
                y: 24,
                width: 120,
                height: 32,
            }),
        },
        UiItem {
            reference: "@e2".to_string(),
            role: "check_box".to_string(),
            name: "Đồng ý".to_string(),
            context: None,
            value: None,
            enabled: Some(false),
            offscreen: None,
            password: None,
            checked: Some(true),
            selected: None,
            expanded: Some("expanded".to_string()),
            more: None,
            bounds: None,
        },
    ];
    let mut indents = HashMap::new();
    indents.insert("@e1".to_string(), 0usize);
    indents.insert("@e2".to_string(), 1usize);

    let popup = json!({
        "window_id": "w-123-abc-789",
        "surface_kind": "dialog",
        "is_modal": true,
        "title": "Xác nhận xóa",
        "dialog_text": "Bạn có chắc chắn muốn xóa hồ sơ này?",
        "controls": [
            { "ref": "@e9", "role": "button", "name": "Đồng ý" }
        ]
    });
    let popup_tree = format_owned_popup_tree(&popup);
    assert!(popup_tree.contains("[owned_dialog w-123-abc-789] \"Xác nhận xóa\" [modal]"));
    assert!(popup_tree.contains("text \"Bạn có chắc chắn muốn xóa hồ sơ này?\""));
    assert!(popup_tree.contains("[@e9] button \"Đồng ý\""));

    let tree = format_ui_tree(&items, Some(&indents), Some(&popup_tree));
    assert!(tree.contains("[@e1] button \"Tìm kiếm\""));
    assert!(tree.contains("  [@e2] check_box \"Đồng ý\" [disabled, checked, expanded=expanded]"));
    assert!(tree.contains("[owned_dialog w-123-abc-789]"));
}

#[test]
fn test_validation_security_and_user_stopped_recovery_reads() {
    let _serial = SERIAL_LIVE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    ensure_isolated_test_scope();
    let hooks = Arc::new(MockVisionHooks::new());

    // Production `WinCoreService::new` strictly enforces `DESKTOP_UNAVAILABLE` if not on `"Default"`
    if !interactive_desktop() {
        let strict_svc = WinCoreService::new(hooks.clone()).expect("spawn strict WinCoreService");
        let desk_err = strict_svc
            .dispatch("windows", &json!({ "limit": 5 }))
            .expect_err("non-Default desktop must return DESKTOP_UNAVAILABLE");
        assert_eq!(desk_err.code, "DESKTOP_UNAVAILABLE");
    }

    let svc = WinCoreService::new_for_current_desktop_testing(hooks.clone())
        .expect("spawn WinCoreService for current test desktop");

    // 1. Mutation classification
    assert!(is_control_mutation(
        "act",
        &json!({ "action": "click", "ref": "@a" })
    ));
    assert!(is_control_mutation("batch", &json!({ "commands": [] })));
    assert!(is_control_mutation("windows", &json!({ "open": true })));
    assert!(!is_control_mutation("windows", &json!({})));
    assert!(!is_control_mutation(
        "system",
        &json!({ "operation": "status" })
    ));
    assert!(is_control_mutation(
        "system",
        &json!({ "operation": "clipboard_clear" })
    ));

    // 2. Hard security shortcut blocks
    let sas_err = svc
        .dispatch(
            "act",
            &json!({ "action": "press_key", "window_id": "w-1-1-1", "key": "Ctrl+Alt+Delete" }),
        )
        .expect_err("Ctrl+Alt+Delete must fail");
    assert_eq!(sas_err.code, "ACTION_UNSUPPORTED");

    let win_l_err = svc
        .dispatch(
            "act",
            &json!({ "action": "press_key", "window_id": "w-1-1-1", "key": "Win+L" }),
        )
        .expect_err("Unforced Win+L must fail");
    assert_eq!(win_l_err.code, "SYSTEM_SHORTCUT");

    let batch_lifecycle_err = svc
        .dispatch(
            "batch",
            &json!({
                "commands": [
                    { "method": "system", "params": { "operation": "control_resume" } }
                ]
            }),
        )
        .expect_err("control_resume inside batch must fail");
    assert_eq!(batch_lifecycle_err.code, "INVALID_ARGUMENT");

    // 3. USER_STOPPED latch: blocks mutations with delivery="not_sent", permits recovery reads!
    let stop_status = svc
        .dispatch("system", &json!({ "operation": "control_stop" }))
        .expect("control_stop succeeds");
    assert_eq!(stop_status["paused"], json!(true));
    assert!(hooks.is_user_stopped());

    for (m, p) in [
        ("act", json!({ "action": "click", "ref": "@old" })),
        (
            "batch",
            json!({ "commands": [{ "method": "windows", "params": {} }] }),
        ),
        ("read", json!({ "operation": "collect", "ref": "@old" })),
        ("lease", json!({ "operation": "begin" })),
        ("presentation", json!({ "operation": "begin" })),
        ("system", json!({ "operation": "clipboard_clear" })),
    ] {
        let err = svc
            .dispatch(m, &p)
            .expect_err("mutation must be blocked while user_stopped");
        assert_eq!(
            err.code, "USER_STOPPED",
            "method {m} should return USER_STOPPED"
        );
        assert_eq!(
            err.details.as_ref().and_then(|d| d.get("delivery")),
            Some(&json!("not_sent"))
        );
    }

    // Recovery reads remain allowed while stopped!
    let sys_status = svc
        .dispatch("system", &json!({ "operation": "status" }))
        .expect("status allowed while stopped");
    assert_eq!(sys_status["control"]["paused"], json!(true));
    assert_eq!(sys_status["accessibility"], json!("UIA3 (CUIAutomation8)"));

    let sess_info = svc
        .dispatch("session", &json!({ "operation": "info" }))
        .expect("session info allowed while stopped");
    assert_eq!(sess_info["session_id"], json!("default"));

    let wins = svc
        .dispatch("windows", &json!({ "limit": 5 }))
        .expect("desktop_windows allowed as recovery read while stopped");
    assert!(wins["windows"].is_array());

    // Explicit control_resume clears latch
    let resumed = svc
        .dispatch("system", &json!({ "operation": "control_resume" }))
        .expect("control_resume succeeds");
    assert_eq!(resumed["paused"], json!(false));
    assert!(!hooks.is_user_stopped());
}

#[test]
fn test_session_and_workflow_lease_lifecycle() {
    let _serial = SERIAL_LIVE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    ensure_isolated_test_scope();

    let svc1 = WinCoreService::new_for_current_desktop_testing(Arc::new(MockVisionHooks::new()))
        .expect("svc1");
    let svc2 = WinCoreService::new_for_current_desktop_testing(Arc::new(MockVisionHooks::new()))
        .expect("svc2");

    // Session lifecycle via HostBridge trait as well
    let info = svc1
        .request("session", &json!({ "operation": "info" }))
        .expect("session info");
    assert_eq!(info["session_id"], json!("default"));

    let started = svc1
        .dispatch("session", &json!({ "operation": "start" }))
        .expect("start new session");
    let minted_id = started["session_id"]
        .as_str()
        .expect("minted session_id")
        .to_string();
    assert!(minted_id.starts_with("session-"));

    let listed = svc1
        .dispatch("session", &json!({ "operation": "list" }))
        .expect("list sessions");
    assert_eq!(listed["current"], json!(minted_id));
    assert!(listed["sessions"].as_array().expect("sessions array").len() >= 2);

    let switched = svc1
        .dispatch(
            "session",
            &json!({ "operation": "switch", "session_id": "default" }),
        )
        .expect("switch back to default");
    assert_eq!(switched["session_id"], json!("default"));

    let switched_back = svc1
        .dispatch(
            "session",
            &json!({ "operation": "switch", "session_id": minted_id }),
        )
        .expect("switch to minted session");
    assert_eq!(switched_back["session_id"], json!(minted_id));

    let reset = svc1
        .dispatch("session", &json!({ "operation": "reset" }))
        .expect("reset session");
    assert_eq!(reset["reset"], json!(true));

    let ended = svc1
        .dispatch(
            "session",
            &json!({ "operation": "end", "session_id": minted_id }),
        )
        .expect("end minted session");
    assert_eq!(ended["ended"], json!(minted_id));
    assert_eq!(ended["session_id"], json!("default"));

    // Workflow lease lifecycle + cross-instance INPUT_BUSY mutex exclusion
    let lease = svc1
        .dispatch("lease", &json!({ "operation": "begin" }))
        .expect("begin workflow lease");
    let token = lease["token"].as_str().expect("lease token").to_string();
    assert!(!token.is_empty());

    // Second service contending for InputLease must get INPUT_BUSY!
    let busy_err = svc2
        .dispatch("lease", &json!({ "operation": "begin" }))
        .expect_err("second service must see INPUT_BUSY while svc1 holds lease");
    assert_eq!(busy_err.code, "INPUT_BUSY");

    // Releasing lease on svc1 frees InputLease for svc2
    let released = svc1
        .dispatch("lease", &json!({ "operation": "end", "token": token }))
        .expect("end workflow lease");
    assert_eq!(released["released"], json!(true));

    let lease2 = svc2
        .dispatch("lease", &json!({ "operation": "begin" }))
        .expect("svc2 acquires lease after svc1 release");
    let tok2 = lease2["token"].as_str().expect("tok2");
    svc2.dispatch("lease", &json!({ "operation": "end", "token": tok2 }))
        .expect("svc2 releases lease");
}

struct ClipboardRestoreGuard {
    backup: Option<agy_win_core::clipboard::ClipboardSnapshot>,
}

impl ClipboardRestoreGuard {
    fn capture() -> Self {
        let backup = save_clipboard_snapshot().ok();
        Self { backup }
    }
}

impl Drop for ClipboardRestoreGuard {
    fn drop(&mut self) {
        if let Some(ref snap) = self.backup {
            let _ = restore_clipboard_snapshot(snap, HWND::default());
        }
    }
}

fn read_raw_cf_html_from_open_clipboard() -> Option<String> {
    let fmt_name = wide_z("HTML Format");
    // SAFETY: Registers/looks up standard Win32 "HTML Format" atom.
    let fmt = unsafe { RegisterClipboardFormatW(PCWSTR(fmt_name.as_ptr())) };
    if fmt == 0 {
        return None;
    }
    // SAFETY: Opens clipboard briefly on test thread and closes before returning.
    unsafe {
        if OpenClipboard(None).is_err() {
            return None;
        }
        let out = (|| {
            let h = GetClipboardData(fmt).ok()?;
            let hg = windows::Win32::Foundation::HGLOBAL(h.0);
            let sz = GlobalSize(hg);
            if sz == 0 {
                return None;
            }
            let ptr = GlobalLock(hg);
            if ptr.is_null() {
                return None;
            }
            let slice = std::slice::from_raw_parts(ptr.cast::<u8>(), sz);
            let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
            let s = String::from_utf8_lossy(&slice[..end]).into_owned();
            let _ = GlobalUnlock(hg);
            Some(s)
        })();
        let _ = CloseClipboard();
        out
    }
}

#[test]
fn test_clipboard_roundtrip_and_nondestructive_paste_sequence_guard() {
    let _serial = SERIAL_LIVE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    ensure_isolated_test_scope();

    let _restore_user_clipboard = ClipboardRestoreGuard::capture();
    let svc = WinCoreService::new_for_current_desktop_testing(Arc::new(MockVisionHooks::new()))
        .expect("WinCoreService");

    // 1. Save snapshot -> set Unicode Vietnamese text -> get text
    let saved = svc
        .dispatch("system", &json!({ "operation": "clipboard_save" }))
        .expect("clipboard_save");
    let snap_token = saved["token"].as_str().expect("token").to_string();

    let vn_text = "Kiểm thử bộ nhớ tạm Tiếng Việt — Nguyễn Đức 2026";
    let set_txt = svc
        .dispatch(
            "system",
            &json!({ "operation": "clipboard_set", "text": vn_text }),
        )
        .expect("clipboard_set text");
    assert_eq!(set_txt["verification"], json!("passed"));

    let got_txt = svc
        .dispatch(
            "system",
            &json!({ "operation": "clipboard_get", "format": "text" }),
        )
        .expect("clipboard_get text");
    assert_eq!(got_txt["text"], json!(vn_text));

    // 2. Temp PNG image roundtrip (`clipboard_set` image_path -> `clipboard_get` format="image")
    let temp_dir = std::env::temp_dir().join("agy_wincore_clip_test");
    let _ = std::fs::create_dir_all(&temp_dir);
    let png_path = temp_dir.join("sample_16x16.png");
    let sample_file = temp_dir.join("tai_lieu_kiem_thu.txt");
    std::fs::write(&sample_file, "Xin chào AGY").expect("write sample text file");

    let png_bytes = make_rgba_png(16, 16);
    std::fs::write(&png_path, &png_bytes).expect("write temp png");

    let set_img = svc
        .dispatch(
            "system",
            &json!({
                "operation": "clipboard_set",
                "image_path": png_path.to_string_lossy()
            }),
        )
        .expect("clipboard_set image_path");
    assert_eq!(set_img["verification"], json!("passed"));
    assert_eq!(set_img["width"], json!(16));
    assert_eq!(set_img["height"], json!(16));

    let got_img = svc
        .dispatch(
            "system",
            &json!({
                "operation": "clipboard_get",
                "format": "image",
                "image": true
            }),
        )
        .expect("clipboard_get image");
    assert_eq!(got_img["width"], json!(16));
    assert_eq!(got_img["height"], json!(16));
    assert!(got_img["image"].as_str().is_some_and(|b64| !b64.is_empty()));

    // 3. File list (`CF_HDROP`) roundtrip
    let set_files = svc
        .dispatch(
            "system",
            &json!({
                "operation": "clipboard_set",
                "file_paths": [sample_file.to_string_lossy()]
            }),
        )
        .expect("clipboard_set file_paths");
    assert_eq!(set_files["format"], json!("files"));
    assert_eq!(set_files["count"], json!(1));

    let got_files = svc
        .dispatch(
            "system",
            &json!({ "operation": "clipboard_get", "format": "files" }),
        )
        .expect("clipboard_get files");
    let file_arr = got_files["file_paths"]
        .as_array()
        .expect("file_paths array");
    assert_eq!(file_arr.len(), 1);
    let returned_path = file_arr[0].as_str().expect("file path string");
    assert!(returned_path.ends_with("tai_lieu_kiem_thu.txt"));

    // 4. Clear clipboard
    let cleared = svc
        .dispatch("system", &json!({ "operation": "clipboard_clear" }))
        .expect("clipboard_clear");
    assert_eq!(cleared["empty"], json!(true));
    let got_cleared = svc
        .dispatch(
            "system",
            &json!({ "operation": "clipboard_get", "format": "text" }),
        )
        .expect("clipboard_get after clear");
    assert!(
        got_cleared["text"].is_null() || got_cleared["text"] == json!(""),
        "expected empty clipboard text after clear, got {got_cleared:?}"
    );

    // 5. Non-destructive `paste_with_saved_clipboard`:
    // Case A: sequence unchanged -> restores previous clipboard automatically!
    write_clipboard_text("Original Secret Clipboard Content", HWND::default())
        .expect("seed original clipboard");
    let mut observed_during_paste: Option<String> = None;
    let mut observed_html_during_paste: Option<String> = None;
    let (restored_a, _) = paste_with_saved_clipboard(
        "Temporary Paste Text — Đặng Văn Ngữ",
        Some("<b>Đặng Văn Ngữ</b>"),
        HWND::default(),
        || {
            let val = read_clipboard_text(500)?;
            observed_during_paste = val["text"].as_str().map(str::to_string);
            observed_html_during_paste = read_raw_cf_html_from_open_clipboard();
            Ok(())
        },
    )
    .expect("paste_with_saved_clipboard case A");
    assert!(
        restored_a,
        "clipboard must be restored when sequence is unchanged"
    );
    assert_eq!(
        observed_during_paste.as_deref(),
        Some("Temporary Paste Text — Đặng Văn Ngữ")
    );
    assert!(observed_html_during_paste
        .as_deref()
        .is_some_and(|h| h.contains("<b>Đặng Văn Ngữ</b>") && h.contains("StartFragment:")));
    assert_eq!(
        read_clipboard_text(500).expect("read after restore")["text"].as_str(),
        Some("Original Secret Clipboard Content")
    );

    // Case B: concurrent clipboard write changes `GetClipboardSequenceNumber()` mid-paste -> MUST NOT clobber!
    write_clipboard_text("Before Concurrent Paste", HWND::default()).expect("seed before B");
    let (restored_b, _) =
        paste_with_saved_clipboard("Transient Paste B", None, HWND::default(), || {
            write_clipboard_text("External User Copy Mid-Paste", HWND::default())?;
            Ok(())
        })
        .expect("paste_with_saved_clipboard case B");
    assert!(
        !restored_b,
        "must NOT overwrite clipboard if sequence number changed during paste"
    );
    assert_eq!(
        read_clipboard_text(500).expect("read after concurrent copy")["text"].as_str(),
        Some("External User Copy Mid-Paste")
    );

    // 6. Restore saved snapshot via `WinCoreService`
    let restored_snap = svc
        .dispatch(
            "system",
            &json!({ "operation": "clipboard_restore", "token": snap_token }),
        )
        .expect("clipboard_restore");
    assert_eq!(restored_snap["restored"], json!(true));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

// ============================================================================
// Live In-Process Non-Activating Win32 Window Harness for Deterministic UIA3 Tests
// ============================================================================

const ID_BTN_SEARCH: usize = 101;
const ID_CHK_AGREE: usize = 102;
const ID_EDT_NAME: usize = 103;
const ID_LBL_STATUS: usize = 104;

static BUTTON_CLICKS: AtomicU32 = AtomicU32::new(0);

unsafe extern "system" fn harness_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let control_id = wparam.0 & 0xFFFF;
            let notify_code = (wparam.0 >> 16) & 0xFFFF;
            if control_id == ID_BTN_SEARCH && notify_code == 0 {
                BUTTON_CLICKS.fetch_add(1, Ordering::SeqCst);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: Destroys harness window on its owning thread.
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: Posts WM_QUIT to exit harness thread message loop cleanly.
            unsafe { windows::Win32::UI::WindowsAndMessaging::PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: Delegates unhandled messages to Win32 default window procedure.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

struct LiveTestWindow {
    hwnd: isize,
    btn_hwnd: isize,
    thread: Option<JoinHandle<()>>,
}

impl LiveTestWindow {
    fn spawn(title: &str) -> Self {
        let title_owned = title.to_string();
        let (tx, rx) = mpsc::channel::<(isize, isize)>();

        let handle = thread::spawn(move || {
            let class_name = wide_z("AgyWinCoreRustTestWindowClass");
            let win_title = wide_z(&title_owned);
            // SAFETY: Standard Win32 window registration, child control creation, and message loop
            // on a dedicated background UI thread using `WS_EX_NOACTIVATE` + `SW_SHOWNOACTIVATE`
            // so the user's active foreground window and cursor are never disturbed.
            unsafe {
                let hmod = GetModuleHandleW(None).unwrap_or_default();
                let hinst = HINSTANCE(hmod.0);
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(harness_wndproc),
                    hInstance: hinst,
                    lpszClassName: PCWSTR(class_name.as_ptr()),
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);

                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    PCWSTR(class_name.as_ptr()),
                    PCWSTR(win_title.as_ptr()),
                    WS_OVERLAPPEDWINDOW,
                    140,
                    140,
                    520,
                    360,
                    None,
                    None,
                    hinst,
                    None,
                )
                .expect("CreateWindowExW main harness");

                let btn_cls = wide_z("BUTTON");
                let edt_cls = wide_z("EDIT");
                let stc_cls = wide_z("STATIC");

                let btn_txt = wide_z("Tìm kiếm hồ sơ");
                let btn = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    PCWSTR(btn_cls.as_ptr()),
                    PCWSTR(btn_txt.as_ptr()),
                    WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_PUSHBUTTON as u32),
                    24,
                    24,
                    180,
                    36,
                    hwnd,
                    HMENU(ID_BTN_SEARCH as *mut _),
                    hinst,
                    None,
                )
                .expect("CreateWindowExW BUTTON");

                let chk_txt = wide_z("Đồng ý điều khoản");
                let _chk = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    PCWSTR(btn_cls.as_ptr()),
                    PCWSTR(chk_txt.as_ptr()),
                    WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_AUTOCHECKBOX as u32),
                    24,
                    76,
                    220,
                    28,
                    hwnd,
                    HMENU(ID_CHK_AGREE as *mut _),
                    hinst,
                    None,
                )
                .expect("CreateWindowExW CHECKBOX");

                let edt_txt = wide_z("Nguyễn Văn A");
                let _edt = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    PCWSTR(edt_cls.as_ptr()),
                    PCWSTR(edt_txt.as_ptr()),
                    WINDOW_STYLE(
                        WS_CHILD.0
                            | WS_VISIBLE.0
                            | WS_BORDER.0
                            | WS_TABSTOP.0
                            | ES_AUTOHSCROLL as u32,
                    ),
                    24,
                    120,
                    260,
                    28,
                    hwnd,
                    HMENU(ID_EDT_NAME as *mut _),
                    hinst,
                    None,
                )
                .expect("CreateWindowExW EDIT");

                let lbl_txt = wide_z("Trạng thái: Sẵn sàng kiểm thử UIA3");
                let _lbl = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    PCWSTR(stc_cls.as_ptr()),
                    PCWSTR(lbl_txt.as_ptr()),
                    WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0),
                    24,
                    168,
                    320,
                    24,
                    hwnd,
                    HMENU(ID_LBL_STATUS as *mut _),
                    hinst,
                    None,
                )
                .expect("CreateWindowExW STATIC");

                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                let _ = tx.send((hwnd.0 as isize, btn.0 as isize));

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        });

        let (hwnd, btn_hwnd) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("harness window creation");
        Self {
            hwnd,
            btn_hwnd,
            thread: Some(handle),
        }
    }

    fn rename_button(&self, new_text: &str) {
        let wide = wide_z(new_text);
        // SAFETY: `SetWindowTextW` safely updates child control text across threads via message send.
        unsafe {
            let _ = SetWindowTextW(HWND(self.btn_hwnd as *mut _), PCWSTR(wide.as_ptr()));
        }
    }
}

impl Drop for LiveTestWindow {
    fn drop(&mut self) {
        // SAFETY: Posts `WM_CLOSE` if window still exists, then joins thread.
        unsafe {
            let _ = PostMessageW(HWND(self.hwnd as *mut _), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[test]
fn test_live_dwm_uia3_observe_find_query_read_act_and_rebind() {
    let _serial = SERIAL_LIVE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    ensure_isolated_test_scope();

    BUTTON_CLICKS.store(0, Ordering::SeqCst);
    let harness_title = "AGY WinCore Rust Harness — Quản Lý Hồ Sơ 2026";
    let harness = LiveTestWindow::spawn(harness_title);

    // Verify direct DWM `extended_frame_bounds` helper on our live HWND
    let dwm_rect = extended_frame_bounds(harness.hwnd).expect("DWM extended_frame_bounds");
    assert!(dwm_rect.width() > 200 && dwm_rect.height() > 150);

    let displays = list_displays();
    assert!(!displays.is_empty(), "must detect at least one monitor");

    let hooks = Arc::new(MockVisionHooks::new());
    let svc = WinCoreService::new_for_current_desktop_testing(hooks).expect("spawn WinCoreService");

    // 1. System read-only diagnostics (`status`, `permissions`, `version`, `list_displays`, `list_apps`, `list_surfaces`, `list_notifications`)
    let status = svc
        .dispatch("system", &json!({ "operation": "status" }))
        .expect("system status");
    assert_eq!(status["platform"], json!("windows"));
    assert_eq!(status["accessibility"], json!("UIA3 (CUIAutomation8)"));

    let perms = svc
        .dispatch("system", &json!({ "operation": "permissions" }))
        .expect("system permissions");
    assert_eq!(perms["interactive_desktop"], json!(interactive_desktop()));

    let ver = svc
        .dispatch("system", &json!({ "operation": "version" }))
        .expect("system version");
    assert!(ver["os_build"].as_str().is_some_and(|s| !s.is_empty()));

    let disp_reply = svc
        .dispatch("system", &json!({ "operation": "list_displays" }))
        .expect("list_displays");
    assert!(!disp_reply["displays"]
        .as_array()
        .expect("displays array")
        .is_empty());

    let apps_reply = svc
        .dispatch("system", &json!({ "operation": "list_apps" }))
        .expect("list_apps");
    assert!(apps_reply["apps"].is_array());

    let surf_reply = svc
        .dispatch("system", &json!({ "operation": "list_surfaces" }))
        .expect("list_surfaces");
    assert!(surf_reply["surfaces"].is_array());

    let notif_reply = svc
        .dispatch("system", &json!({ "operation": "list_notifications" }))
        .expect("list_notifications");
    assert!(notif_reply["source"].is_string());

    // 2. `windows` enumeration with Vietnamese diacritic-insensitive query ("quan ly ho so 2026")
    let mut win_id = String::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let listed = svc
            .dispatch(
                "windows",
                &json!({ "query": "quan ly ho so 2026", "limit": 20 }),
            )
            .expect("desktop_windows");
        if let Some(first) = listed["windows"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|w| w["id"].as_str())
        {
            win_id = first.to_string();
            break;
        }
        thread::sleep(Duration::from_millis(40));
    }
    assert!(
        win_id.starts_with("w-"),
        "expected to discover live harness window id, got {win_id:?}"
    );

    // 3. `window_info` geometry check
    let winfo = svc
        .dispatch(
            "system",
            &json!({ "operation": "window_info", "window_id": win_id }),
        )
        .expect("window_info");
    assert_eq!(winfo["title"], json!(harness_title));
    assert!(winfo["bounds"]["width"].as_i64().unwrap_or(0) > 200);

    // 4. `observe` in both `items` and `tree` format + `since` observation diff!
    let obs_items = svc
        .dispatch(
            "observe",
            &json!({
                "window_id": win_id,
                "interactive_only": false,
                "format": "items"
            }),
        )
        .expect("observe items");
    let snap_id = obs_items["snapshot"]
        .as_str()
        .expect("snapshot id")
        .to_string();
    assert!(
        obs_items["items"]
            .as_array()
            .is_some_and(|arr| arr.len() >= 3),
        "expected at least 3 UIA controls in harness window"
    );

    let obs_tree = svc
        .dispatch(
            "observe",
            &json!({
                "window_id": win_id,
                "interactive_only": false,
                "format": "tree"
            }),
        )
        .expect("observe tree");
    let tree_str = obs_tree["tree"].as_str().expect("tree string");
    assert!(tree_str.contains("Tìm kiếm hồ sơ"));
    assert!(tree_str.contains("Đồng ý điều khoản"));

    let obs_diff = svc
        .dispatch(
            "observe",
            &json!({
                "window_id": win_id,
                "interactive_only": false,
                "since": snap_id
            }),
        )
        .expect("observe diff");
    assert_eq!(obs_diff["mode"], json!("diff"));
    assert!(obs_diff["unchanged"].as_u64().unwrap_or(0) >= 3);

    // 5. `find` with Vietnamese diacritic-insensitive folding & state filtering
    let find_btn = svc
        .dispatch(
            "find",
            &json!({
                "window_id": win_id,
                "role": "button",
                "name": "tim kiem ho so",
                "exact": false,
                "states": { "enabled": true, "offscreen": false }
            }),
        )
        .expect("find button");
    let btn_ref = find_btn["items"][0]["ref"]
        .as_str()
        .expect("button @ref")
        .to_string();

    let find_chk = svc
        .dispatch(
            "find",
            &json!({
                "window_id": win_id,
                "role": "check_box",
                "name": "dong y dieu khoan",
                "exact": false,
                "states": { "checked": false, "enabled": true }
            }),
        )
        .expect("find checkbox");
    let chk_ref = find_chk["items"][0]["ref"]
        .as_str()
        .expect("checkbox @ref")
        .to_string();

    let find_edt = svc
        .dispatch(
            "find",
            &json!({
                "window_id": win_id,
                "role": "edit"
            }),
        )
        .expect("find edit");
    let edt_ref = find_edt["items"][0]["ref"]
        .as_str()
        .expect("edit @ref")
        .to_string();

    // 6. `query` (`get`, `is`, `window_wait`, `text_wait`)
    let q_val = svc
        .dispatch(
            "query",
            &json!({ "operation": "get", "ref": edt_ref, "property": "value" }),
        )
        .expect("query edit value");
    assert_eq!(q_val["value"], json!("Nguyễn Văn A"));

    let q_is = svc
        .dispatch(
            "query",
            &json!({
                "operation": "is",
                "ref": chk_ref,
                "property": "checked",
                "equals": false
            }),
        )
        .expect("query is unchecked");
    assert_eq!(q_is["matches"], json!(true));
    assert_eq!(q_is["verification"], json!("passed"));

    let q_win_wait = svc
        .dispatch(
            "query",
            &json!({
                "operation": "window_wait",
                "query": "quan ly ho so 2026",
                "timeout_ms": 1500
            }),
        )
        .expect("query window_wait");
    assert_eq!(q_win_wait["verification"], json!("passed"));

    let q_txt_wait = svc
        .dispatch(
            "query",
            &json!({
                "operation": "text_wait",
                "window_id": win_id,
                "text": "san sang kiem thu uia3",
                "source": "uia",
                "timeout_ms": 1500
            }),
        )
        .expect("query text_wait");
    assert_eq!(q_txt_wait["verification"], json!("passed"));

    // 7. `read` (`snapshot` via UIA + `ocr` delegated to `VisionHooks`) & `capture` (with SoM marks)
    let snap_read = svc
        .dispatch(
            "read",
            &json!({
                "operation": "snapshot",
                "window_id": win_id
            }),
        )
        .expect("read snapshot");
    let snap_text = snap_read["text"].as_str().expect("snapshot text");
    assert!(snap_text.contains("Trạng thái: Sẵn sàng kiểm thử UIA3"));
    assert!(snap_text.contains("Nguyễn Văn A"));
    assert!(
        !snap_text.contains("Tìm kiếm hồ sơ"),
        "document snapshot must exclude chrome button labels"
    );

    let ocr_read = svc
        .dispatch(
            "read",
            &json!({
                "operation": "ocr",
                "window_id": win_id,
                "language": "vi"
            }),
        )
        .expect("read ocr");
    assert_eq!(ocr_read["source"], json!("windows_ocr"));
    assert!(ocr_read["text"]
        .as_str()
        .is_some_and(|t| t.contains("Lưu thay đổi")));

    let captured = svc
        .dispatch(
            "capture",
            &json!({
                "window_id": win_id,
                "annotate": true
            }),
        )
        .expect("capture with SoM marks");
    assert!(captured["capture_id"]
        .as_str()
        .is_some_and(|t| t.starts_with("cap-")));
    assert!(captured["marks"].as_array().is_some_and(|m| m.len() >= 3));

    // 8. Silent `background: true` actions (zero focus theft, zero cursor movement!)
    // 8a. Background button click via UIA InvokePattern -> triggers Win32 WM_COMMAND!
    let click_res = svc
        .dispatch(
            "act",
            &json!({
                "action": "click",
                "ref": btn_ref,
                "background": true
            }),
        )
        .expect("background click");
    assert_eq!(click_res["delivery"], json!("sent"));
    let click_wait = Instant::now();
    while BUTTON_CLICKS.load(Ordering::SeqCst) < 1
        && click_wait.elapsed() < Duration::from_millis(500)
    {
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(BUTTON_CLICKS.load(Ordering::SeqCst), 1);

    // 8b. Background checkbox `check` with `expect` postcondition + idempotent `already_satisfied`
    let chk_res = svc
        .dispatch(
            "act",
            &json!({
                "action": "check",
                "ref": chk_ref,
                "background": true,
                "expect": { "property": "checked", "equals": true }
            }),
        )
        .expect("background check");
    assert_eq!(chk_res["verification"], json!("passed"));

    let chk_again = svc
        .dispatch(
            "act",
            &json!({
                "action": "check",
                "ref": chk_ref,
                "background": true
            }),
        )
        .expect("idempotent check");
    assert_eq!(chk_again["delivery"], json!("already_satisfied"));

    // 8c. Background `set_value` with `expect` + `observe_after: "diff"` & `clear`
    let set_res = svc
        .dispatch(
            "act",
            &json!({
                "action": "set_value",
                "ref": edt_ref,
                "text": "Trần Thị Bình",
                "background": true,
                "expect": { "property": "value", "equals": "Trần Thị Bình" },
                "observe_after": "diff"
            }),
        )
        .expect("background set_value");
    assert_eq!(set_res["verification"], json!("passed"));
    assert_eq!(set_res["observation"]["mode"], json!("diff"));

    let clear_res = svc
        .dispatch(
            "act",
            &json!({
                "action": "clear",
                "ref": edt_ref,
                "background": true,
                "expect": { "property": "value", "equals": "" }
            }),
        )
        .expect("background clear");
    assert_eq!(clear_res["verification"], json!("passed"));

    // 9. Guarded `@ref` stale-name detection & automatic `rebind_candidates` recovery!
    harness.rename_button("Tìm kiếm nâng cao");
    thread::sleep(Duration::from_millis(40));

    let stale_err = svc
        .dispatch(
            "act",
            &json!({
                "action": "click",
                "ref": btn_ref,
                "background": true
            }),
        )
        .expect_err("renamed button ref must fail with STALE_REF");
    assert_eq!(stale_err.code, "STALE_REF");
    let details = stale_err.details.expect("STALE_REF details");
    assert_eq!(details["stale_reason"], json!("name_changed"));
    assert_eq!(details["delivery"], json!("not_sent"));
    let rebound_ref = details["rebind_candidates"][0]["ref"]
        .as_str()
        .expect("rebind_candidates[0].ref")
        .to_string();
    assert_eq!(
        details["rebind_candidates"][0]["name"],
        json!("Tìm kiếm nâng cao")
    );

    // Invoking the rebound `@ref` succeeds and increments click count to 2!
    let rebound_click = svc
        .dispatch(
            "act",
            &json!({
                "action": "click",
                "ref": rebound_ref,
                "background": true
            }),
        )
        .expect("click rebound ref");
    assert_eq!(rebound_click["delivery"], json!("sent"));
    let click2_wait = Instant::now();
    while BUTTON_CLICKS.load(Ordering::SeqCst) < 2
        && click2_wait.elapsed() < Duration::from_millis(500)
    {
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(BUTTON_CLICKS.load(Ordering::SeqCst), 2);

    // 10. DWM-compensated window geometry (`resize`, `center_window`) & self-PID `PROTECTED_PROCESS` guard
    let resized = svc
        .dispatch(
            "system",
            &json!({
                "operation": "resize",
                "window_id": win_id,
                "width": 560,
                "height": 380
            }),
        )
        .expect("resize harness window");
    assert_eq!(resized["delivery"], json!("sent"));

    let centered = svc
        .dispatch(
            "system",
            &json!({
                "operation": "center_window",
                "window_id": win_id
            }),
        )
        .expect("DWM-compensated center_window");
    assert_eq!(centered["delivery"], json!("sent"));

    let self_close_err = svc
        .dispatch(
            "system",
            &json!({
                "operation": "close_window",
                "window_id": win_id
            }),
        )
        .expect_err("closing helper's own PID window must hit PROTECTED_PROCESS");
    assert_eq!(self_close_err.code, "PROTECTED_PROCESS");
}

#[test]
fn test_com_mta_pin_survives_sequential_service_teardown_churn() {
    let _serial = SERIAL_LIVE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    ensure_isolated_test_scope();

    for round in 0..3 {
        let svc = WinCoreService::new_for_current_desktop_testing(Arc::new(MockVisionHooks::new()))
            .unwrap_or_else(|e| panic!("round {round} spawn failed: {e:?}"));
        let notif = svc
            .dispatch("system", &json!({ "operation": "list_notifications" }))
            .unwrap_or_else(|e| panic!("round {round} list_notifications failed: {e:?}"));
        assert!(notif["source"].is_string());
        drop(svc);
    }
}
