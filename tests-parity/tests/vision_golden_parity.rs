use agy_protocol::{decode_png, tool_result, McpContentBlock, VisionHooks};
use agy_win_vision::{
    available_ocr_languages, hwnd_to_isize, is_interactive_desktop, render_synthetic_text_png,
    window_rect, CaptureRecord, OcrPhraseHit, OcrScanResult, OcrWordHit, RectI, VisionEngine,
};
use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;
use windows::Win32::Foundation::HINSTANCE;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, ShowWindow, SW_SHOWNOACTIVATE, WINDOW_EX_STYLE,
    WS_OVERLAPPEDWINDOW, WS_POPUP,
};
use windows_core::w;

static VISION_PARITY_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn capture_som_mcp_image_stripping_and_zero_image_ocr_contract() {
    let _guard = VISION_PARITY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let engine = VisionEngine::new();
    engine.clear_user_stopped();

    unsafe {
        let hmod = GetModuleHandleW(None).unwrap_or_default();
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("AGY Parity Vision Fixture"),
            WS_OVERLAPPEDWINDOW | WS_POPUP,
            90,
            90,
            340,
            210,
            None,
            None,
            HINSTANCE(hmod.0),
            None,
        )
        .expect("temporary Win32 fixture window should create cleanly");
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

        let wr = window_rect(hwnd).expect("window_rect must exist");
        let cap_data = engine
            .capture_window(
                hwnd_to_isize(hwnd),
                "w-parity-1",
                &json!({
                    "mode": "window",
                    "max_dimension": 600,
                    "annotate": true,
                    "uia_controls": [
                        {
                            "ref": "@btn:save",
                            "role": "button",
                            "name": "Save",
                            "bounds": {
                                "x": wr.left + 30,
                                "y": wr.top + 50,
                                "width": 100,
                                "height": 34
                            }
                        }
                    ]
                }),
            )
            .expect("capture_window should succeed");

        // Pass through MCP `tool_result` and verify `image` bytes are stripped once into MCP image content block
        let mcp = tool_result(&Ok(cap_data));
        assert!(!mcp.is_error);
        assert_eq!(mcp.content.len(), 2, "expected 1 JSON text block + 1 MCP PNG image block");

        let McpContentBlock::Text { text: ref json_text } = mcp.content[0] else {
            panic!("first block must be JSON text");
        };
        let parsed_json: Value = serde_json::from_str(json_text).unwrap();
        assert_eq!(parsed_json["ok"], true);
        assert!(
            parsed_json["image"].is_null(),
            "base64 image bytes MUST be stripped from MCP text block"
        );
        assert_eq!(parsed_json["image_index"], 0);
        assert_eq!(parsed_json["marks"][0]["mark"], 1);
        assert_eq!(parsed_json["marks"][0]["ref"], "@btn:save");

        let McpContentBlock::Image {
            data: ref b64_png,
            mime_type: ref mime,
        } = mcp.content[1]
        else {
            panic!("second block must be MCP image");
        };
        assert_eq!(mime, "image/png");
        let png_bytes = base64::engine::general_purpose::STANDARD
            .decode(b64_png)
            .expect("valid base64 PNG");
        let decoded = decode_png(&png_bytes).expect("valid PNG stream");

        // Verify Set-of-Marks `#31A8FF` outline, `#085CA7` badge fill, and `#FFFFFF` glyph exist in annotated PNG
        let mut saw_azure_outline = false;
        let mut saw_navy_badge = false;
        let mut saw_white_glyph = false;
        for px in decoded.pixels.chunks_exact(decoded.bpp as usize) {
            match (px[0], px[1], px[2]) {
                (49, 168, 255) => saw_azure_outline = true,
                (8, 92, 167) => saw_navy_badge = true,
                (255, 255, 255) => saw_white_glyph = true,
                _ => {}
            }
        }
        assert!(saw_azure_outline, "missing #31A8FF Set-of-Marks outline");
        assert!(saw_navy_badge, "missing #085CA7 Set-of-Marks badge");
        assert!(saw_white_glyph, "missing #FFFFFF Set-of-Marks badge digit");

        // Zero-token OCR window read must emit 0 MCP image blocks if Windows OCR language pack is installed
        if !available_ocr_languages().is_empty() {
            let ocr_data = engine
                .ocr_window(hwnd_to_isize(hwnd), "w-parity-1", &json!({ "mode": "window" }))
                .expect("ocr_window should succeed");
            assert_eq!(ocr_data["source"], "windows_ocr");
            assert_eq!(ocr_data["image_count"], 0);
            let ocr_mcp = tool_result(&Ok(ocr_data));
            assert_eq!(
                ocr_mcp.content.len(),
                1,
                "ocr_window must emit strictly 0 MCP image content blocks"
            );
        }

        let _ = DestroyWindow(hwnd);
    }

    engine.shutdown();
}

#[test]
fn user_stopped_latch_allows_recovery_reads_while_blocking_mutations_and_cursor_parity() {
    let _guard = VISION_PARITY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let engine = VisionEngine::new();
    engine.clear_user_stopped();

    // 1. Latch USER_STOPPED with reason "escape"
    let stopped = engine
        .control_request(
            "control_stop",
            &json!({ "operation": "control_stop", "reason": "escape" }),
        )
        .unwrap();
    assert_eq!(stopped["paused"], true);
    assert_eq!(stopped["stop_reason"], "escape");
    assert!(engine.is_user_stopped());

    // Mutating / control-starting operations MUST fail with USER_STOPPED
    let start_err = engine
        .control_request("control_start", &json!({ "operation": "control_start" }))
        .unwrap_err();
    assert_eq!(start_err.code, "USER_STOPPED");
    assert_eq!(start_err.details.as_ref().unwrap()["stop_reason"], "escape");

    let check_err = engine.check_not_stopped().unwrap_err();
    assert_eq!(check_err.code, "USER_STOPPED");
    let delay_err = engine.delay(20).unwrap_err();
    assert_eq!(delay_err.code, "USER_STOPPED");

    // Matches `DesktopService.Presentation.cs:23`: `EnsureDesktop(); ControlPresentation.Check();`
    let expected_lease_code = if is_interactive_desktop() {
        "USER_STOPPED"
    } else {
        "DESKTOP_UNAVAILABLE"
    };
    let lease_err = engine
        .presentation_request(&json!({ "operation": "begin", "virtual_cursor": true }))
        .unwrap_err();
    assert_eq!(lease_err.code, expected_lease_code);

    let desk_lease_err = engine
        .presentation_request(&json!({ "operation": "begin_desktop" }))
        .unwrap_err();
    assert_eq!(desk_lease_err.code, expected_lease_code);

    // Read-only status & OCR inspections MUST still succeed during USER_STOPPED recovery
    let status_during_stop = engine
        .control_request("control_status", &json!({}))
        .expect("control_status read must succeed while USER_STOPPED");
    assert_eq!(status_during_stop["paused"], true);
    assert_eq!(status_during_stop["stop_reason"], "escape");

    if !available_ocr_languages().is_empty() {
        let png = render_synthetic_text_png(280, 70, &[("Recovery Read", 18, 18, 18, true)])
            .expect("synthetic PNG");
        let ocr_during_stop = engine
            .ocr_png(&png, Some("auto"), 4000)
            .expect("read-only OCR must succeed while USER_STOPPED is latched");
        assert!(ocr_during_stop["text"]
            .as_str()
            .unwrap_or("")
            .to_lowercase()
            .contains("recovery"));
    }

    // Explicit control_resume clears latch
    let resumed = engine
        .control_request("control_resume", &json!({ "operation": "control_resume" }))
        .unwrap();
    assert_eq!(resumed["paused"], false);
    assert!(resumed["stop_reason"].is_null());
    assert!(!engine.is_user_stopped());

    // 2. Cached OCR `resolve_capture` exact guard + single-use consumption
    let cid = engine.captures().next_capture_id();
    engine.captures().insert(CaptureRecord {
        id: cid.clone(),
        window_id: Some("w-ocr-1".to_string()),
        hwnd: None,
        window_rect: Some(RectI::from_xywh(100, 100, 500, 300)),
        source_rect: RectI::from_xywh(100, 100, 500, 300),
        image_width: 500,
        image_height: 300,
        created_at: Instant::now(),
        display_id: None,
        display_bounds: None,
        window_baselines: HashMap::new(),
        hwnd_baselines: HashMap::new(),
        marks: Vec::new(),
        ocr_scan: Some(OcrScanResult {
            text: "Don't Save  Save".to_string(),
            language: "en-US".to_string(),
            available_languages: vec!["en-US".to_string()],
            scale: 1.0,
            row_count: 1,
            phrases: vec![
                OcrPhraseHit {
                    index: 1,
                    text: "Don't Save".to_string(),
                    screen_bounds: RectI::from_xywh(140, 220, 110, 28),
                    screen_x: 195,
                    screen_y: 234,
                    words: vec![
                        OcrWordHit {
                            text: "Don't".to_string(),
                            screen_bounds: RectI::from_xywh(140, 220, 50, 28),
                            screen_x: 165,
                            screen_y: 234,
                            phrase_index: 1,
                        },
                        OcrWordHit {
                            text: "Save".to_string(),
                            screen_bounds: RectI::from_xywh(198, 220, 52, 28),
                            screen_x: 224,
                            screen_y: 234,
                            phrase_index: 1,
                        },
                    ],
                },
                OcrPhraseHit {
                    index: 2,
                    text: "Save".to_string(),
                    screen_bounds: RectI::from_xywh(340, 220, 64, 28),
                    screen_x: 372,
                    screen_y: 234,
                    words: vec![OcrWordHit {
                        text: "Save".to_string(),
                        screen_bounds: RectI::from_xywh(340, 220, 64, 28),
                        screen_x: 372,
                        screen_y: 234,
                        phrase_index: 2,
                    }],
                },
            ],
            words: Vec::new(),
            elapsed_ms: 8,
        }),
    });

    let resolved_ocr = engine
        .control_request(
            "resolve_capture",
            &json!({
                "capture_id": cid,
                "window_id": "w-ocr-1",
                "query": "Save",
                "exact": true,
                "consume": true
            }),
        )
        .unwrap();
    let matches = resolved_ocr["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1, "exact Save must never match Don't Save");
    assert_eq!(matches[0]["screen_x"], 372);

    let second_try = engine
        .control_request(
            "resolve_capture",
            &json!({
                "capture_id": cid,
                "window_id": "w-ocr-1",
                "query": "Save",
                "exact": true
            }),
        )
        .unwrap_err();
    assert_eq!(second_try.code, "STALE_CAPTURE");

    // 3. Multi-agent cursor profile limits (`CACHE_LIMIT`, `AGENT_REQUIRED`, `AGENT_NOT_FOUND`, range reset)
    for idx in 0..8 {
        let name = format!("agent-{idx}");
        engine
            .control_request(
                "cursor_config",
                &json!({
                    "agent": name,
                    "cursor": {
                        "enabled": false,
                        "travel_min_ms": 80,
                        "travel_max_ms": 180,
                        "multi_agent": true
                    }
                }),
            )
            .unwrap();
    }
    let ninth_err = engine
        .control_request(
            "cursor_config",
            &json!({
                "agent": "agent-overflow",
                "cursor": { "enabled": false }
            }),
        )
        .unwrap_err();
    assert_eq!(ninth_err.code, "CACHE_LIMIT");

    let missing_agent_err = engine
        .presentation_request(&json!({ "operation": "select_agent" }))
        .unwrap_err();
    assert_eq!(missing_agent_err.code, "AGENT_REQUIRED");

    let unknown_agent_err = engine
        .presentation_request(&json!({ "operation": "select_agent", "agent": "ghost" }))
        .unwrap_err();
    assert_eq!(unknown_agent_err.code, "AGENT_NOT_FOUND");

    // Updating `travel_ms` clears `travel_min_ms` & `travel_max_ms` (DesktopService.Cursor.cs:56)
    let updated = engine
        .control_request(
            "cursor_config",
            &json!({
                "agent": "agent-0",
                "cursor": { "enabled": false, "travel_ms": 110 }
            }),
        )
        .unwrap();
    let p0 = updated["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["agent"] == "agent-0")
        .unwrap();
    assert_eq!(p0["travel_ms"], 110);
    assert!(p0["travel_min_ms"].is_null());
    assert!(p0["travel_max_ms"].is_null());

    for idx in 0..8 {
        let _ = engine.control_request(
            "cursor_remove",
            &json!({ "agent": format!("agent-{idx}") }),
        );
    }
    engine.shutdown();
}
