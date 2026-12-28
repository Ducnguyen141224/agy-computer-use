pub mod browser_tools;
pub mod error;
pub mod guides;
pub mod som_png;
pub mod task_context;
pub mod text_fold;
pub mod tools;
pub mod traits;

pub use browser_tools::{browser_url, validate_browser_call};
pub use error::{
    envelope_to_result, err_envelope, ok_envelope, result_to_envelope, tool_result,
    tool_result_from_envelope, AgyError, AgyResult, CallToolResult, McpContentBlock,
};
pub use guides::{
    get_guide, list_guide_resources, read_guide_resource, GuideResource, GuideResourceContent,
    GUIDES, GUIDE_TOPICS, INSTRUCTIONS,
};
pub use som_png::{
    annotate_png, annotate_png_json, decode_png, encode_png, fit_png, FittedPng, PngImage,
    SomBounds, SomMark,
};
pub use task_context::{
    ObservationSummary, TaskContext, TaskContextCapsule, TaskContextStore, UnresolvedAction,
    VerifiedCondition, TASK_CONTEXT_NOTE,
};
pub use text_fold::{fold_search_text, js_math_round, matches_loose, normalize_role};
pub use tools::{
    find_tool, tools, validate, validate_call, validate_call_by_name, validate_schema,
    ToolAnnotations, ToolDefinition,
};
pub use traits::{HostBridge, NoopHostBridge, NoopVisionHooks, VisionHooks};

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn schema(name: &str) -> &'static Value {
        &find_tool(name).expect("tool exists").input_schema
    }

    fn valid(name: &str, args: Value) {
        validate_call_by_name(name, &args)
            .unwrap_or_else(|e| panic!("expected {name}({args}) to be valid, got: {e:?}"));
    }

    fn invalid(name: &str, args: Value) {
        assert!(
            validate_call_by_name(name, &args).is_err(),
            "expected {name}({args}) to fail validation"
        );
    }

    #[test]
    fn only_stopped_workflows_include_direct_resume_guidance() {
        for code in ["USER_STOPPED", "BROWSER_TIMEOUT"] {
            let result = tool_result(&Ok(json!({
                "execution_status":"failed", "verification":"failed",
                "error":{"code":code}, "recovery":{"scoped_browser":true}
            })));
            let McpContentBlock::Text { ref text } = result.content[0] else {
                panic!("missing workflow error");
            };
            let body: Value = serde_json::from_str(text).unwrap();
            assert!(result.is_error);
            assert_eq!(body["recovery"]["scoped_browser"], true);
            assert_eq!(body.get("control_recovery").is_some(), code == "USER_STOPPED");
        }
        let result = tool_result(&Ok(json!({"result":{"error":{"code":"USER_STOPPED"}}})));
        let McpContentBlock::Text { ref text } = result.content[0] else {
            panic!("missing result");
        };
        assert!(!text.contains("control_recovery"));
    }

    #[test]
    fn live_reads_scope_wait_and_baseline_to_the_tab() {
        valid("browser_read", json!({"operation":"live","tab_id":"t","tail":true,"after":"r","wait_ms":5000}));
        for args in [
            json!({"operation":"live","tab_id":"t","wait_ms":300}),
            json!({"operation":"live","tab_id":"t","ref":"b1"}),
            json!({"operation":"live","tab_id":"t","after":"r","wait_ms":300,"timeout_ms":300}),
            json!({"operation":"text","tab_id":"t","after":"r"}),
            json!({"operation":"snapshot","tab_id":"t","tail":true}),
        ] {
            invalid("browser_read", args);
        }
    }

    #[test]
    fn reader_continuations_and_batch_lifecycle_guards() {
        for bad in [
            json!({"operation": "snapshot"}),
            json!({"operation": "snapshot", "window_id": "w", "reader_id": "r"}),
            json!({"operation": "collect"}),
            json!({"operation": "collect", "root_ref": "@a", "reader_id": "r"}),
            json!({"operation": "collect", "reader_id": "r", "direction": "up"}),
            json!({"operation": "collect", "root_ref": "@a", "budget_ms": 12000}),
        ] {
            invalid("desktop_read", bad);
        }
        valid(
            "desktop_read",
            json!({"operation": "collect", "reader_id": "r", "max_pages": 2}),
        );
        for op in ["control_resume", "control_start", "control_end"] {
            invalid(
                "desktop_batch",
                json!({"commands": [{"tool": "desktop_system", "arguments": {"operation": op}}]}),
            );
        }
    }

    #[test]
    fn unknown_arguments_oversized_observations_and_invalid_actions_fail() {
        assert!(validate(schema("desktop_act"), &json!({"action": "run_shell"})).is_err());
        assert!(validate(
            schema("desktop_observe"),
            &json!({"window_id": "w", "limit": 10000})
        )
        .is_err());
        assert!(validate(
            schema("desktop_act"),
            &json!({"action": "click", "shell": "anything"})
        )
        .is_err());
        let too_long = "a".repeat(10001);
        assert!(validate(
            schema("desktop_act"),
            &json!({"action": "set_value", "text": too_long})
        )
        .is_err());
        assert!(validate(
            schema("desktop_capture"),
            &json!({"window_id": "w", "region": {"x": 0}})
        )
        .is_err());
    }

    #[test]
    fn capture_bytes_occur_only_once_in_mcp_image_block_and_guest_result_cannot_forge_images() {
        let result = tool_result(&Ok(
            json!({ "capture_id": "c1", "image": "fake-image-bytes" }),
        ));
        assert!(!result.is_error);
        assert_eq!(result.content.len(), 2);
        let McpContentBlock::Text { ref text } = result.content[0] else {
            panic!("expected text block");
        };
        assert!(!text.contains("fake-image-bytes"));
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["image_index"], 0);
        assert_eq!(
            result.content[1],
            McpContentBlock::Image {
                data: "fake-image-bytes".to_string(),
                mime_type: "image/png".to_string()
            }
        );
        let as_json = serde_json::to_value(&result).unwrap();
        assert!(as_json.get("structuredContent").is_none());

        // Forged image inside guest `result` or `emitted` must stay plain JSON, not MCP image block
        let workflow_res = tool_result(&Ok(json!({
            "execution_status": "completed",
            "result": { "image": "forged-by-guest" },
            "emitted": [{ "image": "forged-emit" }],
            "artifacts": [{ "image": "real-artifact-png" }]
        })));
        assert_eq!(workflow_res.content.len(), 2);
        assert_eq!(
            workflow_res.content[1],
            McpContentBlock::Image {
                data: "real-artifact-png".to_string(),
                mime_type: "image/png".to_string()
            }
        );
    }

    #[test]
    fn failed_postcondition_is_exposed_as_mcp_error() {
        let result = tool_result(&Ok(json!({ "delivery": "sent", "verification": "failed" })));
        assert!(result.is_error);
        let McpContentBlock::Text { ref text } = result.content[0] else {
            panic!("expected text block");
        };
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["ok"], false);
        assert_eq!(parsed["delivery"], "sent");
    }

    #[test]
    fn whole_batch_preflight_and_dynamic_state_maps() {
        invalid(
            "desktop_batch",
            json!({
                "commands": [
                    { "tool": "desktop_act", "arguments": { "action": "set_value", "ref": "@existing", "text": "valid" } },
                    { "tool": "desktop_act", "arguments": { "action": "click" } }
                ]
            }),
        );
        invalid(
            "desktop_batch",
            json!({
                "commands": [
                    { "tool": "desktop_act", "arguments": { "action": "check", "ref": "@existing", "expect": { "property": "checked", "equals": "yes" } } }
                ]
            }),
        );

        invalid(
            "desktop_find",
            json!({ "window_id": "w", "states": { "unsupported_state": true } }),
        );
        invalid(
            "desktop_find",
            json!({ "window_id": "w", "states": { "readonly": "false" } }),
        );
        invalid("desktop_find", json!({ "window_id": "w", "states": {} }));
        valid(
            "desktop_find",
            json!({ "window_id": "w", "automation_id": "field", "states": { "readonly": false, "enabled": true } }),
        );
    }

    #[test]
    fn secure_attention_and_desktop_shortcuts() {
        invalid(
            "desktop_act",
            json!({ "action": "press_key", "ref": "@field", "key": "Ctrl+Alt+Delete", "force": true }),
        );
        invalid(
            "desktop_act",
            json!({ "action": "press_key", "ref": "@field", "key": "Meta+L" }),
        );
        invalid(
            "desktop_act",
            json!({ "action": "press_key", "ref": "@field", "key": "Cmd+Win+A" }),
        );
        valid(
            "desktop_act",
            json!({ "action": "press_key", "ref": "@field", "key": "Win+L", "force": true }),
        );
        valid(
            "desktop_act",
            json!({ "action": "press_key", "ref": "@field", "key": "Ctrl+A" }),
        );
    }

    #[test]
    fn batch_images_mapped_once_and_launch_gesture_conflicts_fail() {
        let batch = tool_result(&Ok(json!({
            "results": [
                { "ok": true, "data": { "image": "first-png" } },
                { "ok": true, "data": { "image": "second-png" } }
            ]
        })));
        assert!(!batch.is_error);
        let McpContentBlock::Text { ref text } = batch.content[0] else {
            panic!("expected text");
        };
        assert!(!text.contains("first-png"));
        let data: Value = serde_json::from_str(text).unwrap();
        assert_eq!(data["results"][0]["data"]["image_index"], 0);
        assert_eq!(data["results"][1]["data"]["image_index"], 1);
        assert_eq!(batch.content.len(), 3);

        invalid(
            "desktop_system",
            json!({ "operation": "launch", "app": "test\0.exe" }),
        );
        invalid(
            "desktop_system",
            json!({ "operation": "launch", "app": "browser.exe", "args": ["--headless"], "activate": true }),
        );
        invalid(
            "desktop_act",
            json!({ "action": "click", "ref": "@r", "modifiers": ["ctrl", "ctrl"] }),
        );
        invalid(
            "desktop_act",
            json!({ "action": "drag", "ref": "@r", "to_ref": "@other", "to_x": 2 }),
        );
    }

    #[test]
    fn desktop_ocr_click_mark_paste_select_text_background_and_tiling_contracts() {
        assert_eq!(tools().len(), 20);
        assert_eq!(
            find_tool("desktop_find").unwrap().input_schema["properties"]["interactive_only"]
                ["default"],
            json!(false)
        );

        valid(
            "desktop_act",
            json!({ "action": "click_mark", "window_id": "w", "capture_id": "c1", "mark": 3, "modifiers": ["ctrl"], "observe_after": "diff", "settle_ms": 100 }),
        );
        valid(
            "desktop_act",
            json!({ "action": "type_text", "window_id": "w", "text": "hello canvas" }),
        );
        valid(
            "desktop_read",
            json!({ "operation": "ocr", "window_id": "w", "granularity": "word", "language": "auto", "max_marks": 80, "region": { "x": 0, "y": 0, "width": 200, "height": 100 } }),
        );
        valid(
            "desktop_act",
            json!({ "action": "click_ocr", "window_id": "w", "text": "Save Changes", "exact": false, "index": 1, "observe_after": "diff" }),
        );
        valid(
            "desktop_capture",
            json!({ "window_id": "w", "annotate": true, "include_ocr": true, "language": "auto", "max_marks": 40 }),
        );
        invalid(
            "desktop_capture",
            json!({ "display_id": "\\\\.\\DISPLAY1", "annotate": true }),
        );
        invalid(
            "desktop_capture",
            json!({ "window_id": "w", "include_ocr": true }),
        );

        valid(
            "desktop_query",
            json!({ "operation": "ocr_wait", "window_id": "w", "text": "Ready", "exact": false, "language": "auto" }),
        );
        valid(
            "desktop_system",
            json!({ "operation": "set_topmost", "window_id": "w", "topmost": true }),
        );
        invalid(
            "desktop_system",
            json!({ "operation": "set_topmost", "window_id": "w" }),
        );

        // v1.3 paste / select_text / background / tree
        valid(
            "desktop_observe",
            json!({ "window_id": "w", "format": "tree", "depth": 4 }),
        );
        invalid(
            "desktop_observe",
            json!({ "window_id": "w", "format": "xml" }),
        );
        valid(
            "desktop_act",
            json!({ "action": "paste", "ref": "@edit1", "text": "Hello World", "html": "<b>Hello</b> World" }),
        );
        for bad_paste in [
            json!({ "action": "paste", "text": "no target" }),
            json!({ "action": "paste", "ref": "@edit1" }),
            json!({ "action": "paste", "ref": "@edit1", "text": "bad\0null" }),
            json!({ "action": "paste", "ref": "@edit1", "text": "ok", "html": "bad\0html" }),
            json!({ "action": "type_text", "ref": "@edit1", "text": "hi", "html": "<b>nope</b>" }),
        ] {
            invalid("desktop_act", bad_paste);
        }

        valid(
            "desktop_act",
            json!({ "action": "select_text", "ref": "@doc1", "text": "target phrase", "prefix": "before ", "suffix": " after" }),
        );
        for bad_sel in [
            json!({ "action": "select_text", "window_id": "w", "text": "needs ref" }),
            json!({ "action": "select_text", "ref": "@doc1", "text": "" }),
            json!({ "action": "click", "ref": "@doc1", "prefix": "nope" }),
        ] {
            invalid("desktop_act", bad_sel);
        }

        valid(
            "desktop_act",
            json!({ "action": "click", "ref": "@btn", "background": true }),
        );
        for bad_bg in [
            json!({ "action": "right_click", "ref": "@btn", "background": true }),
            json!({ "action": "type_text", "ref": "@inp", "text": "hi", "background": true }),
            json!({ "action": "click", "ref": "@btn", "button": "right", "background": true }),
            json!({ "action": "click", "ref": "@btn", "modifiers": ["ctrl"], "background": true }),
            json!({ "action": "click", "ref": "@btn", "count": 2, "background": true }),
        ] {
            invalid("desktop_act", bad_bg);
        }
    }

    #[test]
    fn browser_tools_and_url_contracts() {
        for bad_url in [
            "file:///C:/Windows/win.ini",
            "javascript:alert(1)",
            "data:text/html,test",
            "chrome://settings",
            "/relative",
            "https://user:secret@example.com/",
        ] {
            assert!(browser_url(bad_url).is_err(), "{bad_url} should fail");
        }
        assert_eq!(browser_url("about:blank").unwrap(), "about:blank");
        assert_eq!(
            browser_url("https://example.com").unwrap(),
            "https://example.com/"
        );

        valid("browser_session", json!({"operation": "start"}));
        valid(
            "browser_session",
            json!({"operation": "start", "chrome_profile": "Profile 1"}),
        );
        invalid(
            "browser_session",
            json!({"operation": "start", "headless": true}),
        );
        valid(
            "browser_session",
            json!({"operation": "start", "connection": "isolated", "headless": true}),
        );
        invalid(
            "browser_session",
            json!({"operation": "start", "connection": "isolated", "profile": "../escape"}),
        );

        for blocked_key in [
            "Control+Shift+T",
            "Control+Shift+V",
            "Alt+Shift+Tab",
            "Control+F4",
            "Alt+F4",
            "Control+Ctrl+A",
            "Control+V",
            "Control+L",
        ] {
            invalid(
                "browser_act",
                json!({"tab_id": "t", "action": "press", "ref": "b1", "key": blocked_key}),
            );
        }
        valid(
            "browser_act",
            json!({"tab_id": "t", "action": "press", "ref": "b1", "key": "Shift+Ctrl+A"}),
        );
        valid(
            "browser_act",
            json!({"tab_id": "t", "action": "press", "ref": "b1", "key": "Shift+Enter"}),
        );
        valid(
            "browser_tabs",
            json!({"operation": "claim_tab", "candidate_id": "utab-1", "expected_url": "https://example.com/doc", "expected_title": "My Doc"}),
        );
        invalid(
            "browser_tabs",
            json!({"operation": "claim_tab", "candidate_id": "utab-1", "expected_url": "https://example.com/doc"}),
        );
    }

    #[test]
    fn som_png_fit_and_annotate_pixel_exact() {
        // 1. fit_png nearest-neighbor 2000x1000 -> 1600x800
        let width = 2000u32;
        let height = 1000u32;
        let bpp = 4usize;
        let mut pixels = vec![255u8; (width as usize) * (height as usize) * bpp];
        let idx = (500 * (width as usize) + 1000) * bpp;
        pixels[idx..idx + 4].copy_from_slice(&[10, 20, 30, 255]);
        let src = encode_png(&PngImage {
            width,
            height,
            color_type: 6,
            bpp,
            pixels,
        })
        .unwrap();
        let fitted = fit_png(&src, 1600).unwrap();
        assert_eq!(fitted.width, 1600);
        assert_eq!(fitted.height, 800);
        let decoded = decode_png(&fitted.image).unwrap();
        let scaled = (400 * 1600 + 800) * 4;
        assert_eq!(&decoded.pixels[scaled..scaled + 4], &[10, 20, 30, 255]);
        let small = fit_png(&fitted.image, 1600).unwrap();
        assert_eq!(small.image, fitted.image);

        // 2. annotate_png exact pixels pixel-exact Set-of-Marks badge rendering
        let w2 = 160u32;
        let h2 = 100u32;
        let src2 = encode_png(&PngImage {
            width: w2,
            height: h2,
            color_type: 6,
            bpp: 4,
            pixels: vec![255u8; (w2 as usize) * (h2 as usize) * 4],
        })
        .unwrap();
        let out2 = annotate_png(
            &src2,
            &[SomMark {
                mark: 1,
                bounds: SomBounds {
                    x: 30.0,
                    y: 40.0,
                    width: 60.0,
                    height: 24.0,
                },
            }],
        )
        .unwrap();
        let dec2 = decode_png(&out2).unwrap();
        let px = |x: u32, y: u32| -> [u8; 3] {
            let i = ((y * w2 + x) * 4) as usize;
            [dec2.pixels[i], dec2.pixels[i + 1], dec2.pixels[i + 2]]
        };
        assert_eq!(px(30, 40), [49, 168, 255]); // #31A8FF outline
        assert_eq!(px(33, 24), [8, 92, 167]); // #085CA7 badge fill
        assert_eq!(px(38, 23), [255, 255, 255]); // #FFFFFF digit '1'
    }

    #[test]
    fn guides_task_context_and_diacritic_folding() {
        assert_eq!(list_guide_resources().len(), 11);
        for topic in GUIDE_TOPICS {
            let res = read_guide_resource(&format!("agy://guides/{topic}")).unwrap();
            assert!(!res.text.is_empty());
        }
        assert!(read_guide_resource("agy://guides/nonexistent").is_err());

        // Vietnamese folding
        assert_eq!(
            fold_search_text("Đăng nhập   Hệ Thống"),
            "dang nhap he thong"
        );
        assert!(matches_loose("Nút Lưu thay đổi", "luu thay doi"));

        // TaskContext uncertainty & fresh-read reconciliation
        let mut store = TaskContextStore::new();
        let cap = store
            .command(&json!({
                "operation": "update",
                "goal": "Submit invoice",
                "constraints": ["No duplicate submit"],
                "next_step": "Click submit"
            }))
            .unwrap();
        assert_eq!(cap["goal"], "Submit invoice");

        store
            .current_mut()
            .uncertain("act", &json!({"action": "click"}), "HELPER_TIMEOUT", None);
        // Cannot reconcile before a fresh read
        let err = store
            .command(&json!({"operation": "reconcile", "recovery_note": "Checked window"}))
            .unwrap_err();
        assert_eq!(err.code, "FRESH_READ_REQUIRED");

        // Fresh UI read advances read_revision
        store.current_mut().record(
            "observe",
            &json!({"window_id": "w-1"}),
            &Ok(json!({"window_id": "w-1", "snapshot": "s-1", "complete": true})),
        );
        let reconciled = store
            .command(&json!({"operation": "reconcile", "recovery_note": "Confirmed not submitted"}))
            .unwrap();
        assert!(reconciled["unresolved_action"].is_null());
        assert_eq!(reconciled["recovery_note"], "Confirmed not submitted");
    }
}
