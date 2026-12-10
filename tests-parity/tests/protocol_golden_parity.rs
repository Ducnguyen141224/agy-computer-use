use agy_protocol::{
    annotate_png, browser_url, decode_png, encode_png, fit_png, list_guide_resources,
    read_guide_resource, tool_result_from_envelope, tools, validate_call_by_name, PngImage,
    SomBounds, SomMark, TaskContext, INSTRUCTIONS,
};
use agy_tests_parity::fixtures_dir;
use serde_json::{json, Value};
use std::fs;

fn load_fixture(name: &str) -> Value {
    let raw = fs::read_to_string(fixtures_dir().join(name))
        .unwrap_or_else(|e| panic!("failed reading fixture {name}: {e}"));
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("invalid JSON in {name}: {e}"))
}

#[test]
fn golden_tools_list_exact_20_schemas_annotations_and_instructions() {
    let gt = load_fixture("tools_list.json");
    assert_eq!(gt["tool_count"].as_u64(), Some(20));
    assert_eq!(gt["server"]["instructions"].as_str(), Some(INSTRUCTIONS));

    let rs_tools = tools();
    assert_eq!(rs_tools.len(), 20);

    let gt_names: Vec<&str> = gt["tool_names"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    let rs_names: Vec<&str> = rs_tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(rs_names, gt_names, "tool order or names mismatch");

    let gt_arr = gt["tools"].as_array().unwrap();
    for (idx, (gt_tool, rs_tool)) in gt_arr.iter().zip(rs_tools.iter()).enumerate() {
        let rs_json = serde_json::to_value(rs_tool).unwrap();
        assert_eq!(
            &rs_json, gt_tool,
            "tool #{idx} ({}) JSON schema/annotations mismatch",
            rs_tool.name
        );
    }
}

#[test]
fn golden_resources_list_and_read_all_11_guides() {
    let gt = load_fixture("resources_guides.json");
    assert_eq!(gt["resource_count"].as_u64(), Some(11));

    let rs_list = json!({ "resources": list_guide_resources() });
    assert_eq!(rs_list, gt["resources_list"], "resources/list mismatch");

    for (uri, expected_payload) in gt["resources_read"].as_object().unwrap() {
        let rs_content = read_guide_resource(uri)
            .unwrap_or_else(|e| panic!("expected read_guide_resource({uri}) to succeed: {e}"));
        let rs_payload = json!({ "contents": [rs_content] });
        assert_eq!(&rs_payload, expected_payload, "guide content mismatch for {uri}");
    }

    assert!(read_guide_resource("agy://guides/unknown").is_err());
    assert!(read_guide_resource("https://example.com/core").is_err());
}

#[test]
fn golden_validation_matrix_206_cases_plus_exact_error_messages() {
    let gt = load_fixture("validation_matrix.json");
    let cases = gt["cases"].as_array().unwrap();
    assert!(cases.len() >= 200, "expected >=200 recorded validation cases");

    let mut message_diffs = Vec::new();
    for entry in cases {
        let idx = entry["index"].as_u64().unwrap();
        let tool = entry["tool"].as_str().unwrap();
        let args = &entry["args"];
        let expected_valid = entry["valid"].as_bool().unwrap();
        let expected_msg = entry["error_message"].as_str();

        let res = validate_call_by_name(tool, args);
        assert_eq!(
            res.is_ok(),
            expected_valid,
            "validation verdict mismatch on case #{idx} ({tool} {args}): expected valid={expected_valid}, got {res:?}"
        );
        if let (Err(err), Some(exp)) = (res, expected_msg) {
            if err.message != exp {
                message_diffs.push(format!(
                    "case #{idx} ({tool}): expected msg={exp:?}, rust msg={:?}",
                    err.message
                ));
            }
        }
    }
    assert!(
        message_diffs.is_empty(),
        "validation error message mismatches:\n{}",
        message_diffs.join("\n")
    );
}

#[test]
fn golden_tool_result_and_browser_url_parity() {
    let gt = load_fixture("validation_matrix.json");
    let tr = &gt["tool_result_golden"];

    let cases = [
        (
            "single_capture",
            json!({ "ok": true, "data": { "capture_id": "c1", "image": "fake-image-bytes" } }),
        ),
        (
            "batch_captures",
            json!({ "ok": true, "data": { "results": [{ "ok": true, "data": { "image": "first-png" } }, { "ok": true, "data": { "image": "second-png" } }] } }),
        ),
        (
            "failed_verification",
            json!({ "ok": true, "data": { "delivery": "sent", "verification": "failed" } }),
        ),
        (
            "forged_runtime_image_blocked",
            json!({ "ok": true, "data": { "result": { "image": "fabricated" }, "emitted": [{ "image": "fabricated-too" }], "artifacts": [{ "image": "actual-capture" }] } }),
        ),
        (
            "error_envelope",
            json!({ "ok": false, "error": { "code": "USER_STOPPED", "message": "Escape stopped control.", "details": { "delivery": "not_sent" } } }),
        ),
    ];

    for (label, input_env) in cases {
        let rs_out = serde_json::to_value(tool_result_from_envelope(&input_env)).unwrap();
        assert_eq!(&rs_out, &tr[label], "toolResult mismatch on {label}");
    }

    for entry in gt["browser_url_golden"].as_array().unwrap() {
        let input = entry["input"].as_str().unwrap();
        let expected_ok = entry["ok"].as_bool().unwrap();
        let res = browser_url(input);
        assert_eq!(res.is_ok(), expected_ok, "browser_url({input}) mismatch");
        if expected_ok {
            assert_eq!(res.unwrap(), entry["normalized"].as_str().unwrap());
        } else {
            let err = res.unwrap_err();
            assert_eq!(err.code, entry["code"].as_str().unwrap());
            assert_eq!(err.message, entry["message"].as_str().unwrap());
        }
    }
}

#[test]
fn golden_som_png_fit_and_annotate_with_badge_collision_nudging() {
    let gt = load_fixture("som_png_golden.json");

    // 1. fitPng
    let big_w = 2000u32;
    let big_h = 1000u32;
    let mut big_pixels = vec![255u8; (big_w * big_h * 4) as usize];
    let marker_off = ((500 * big_w + 1000) * 4) as usize;
    big_pixels[marker_off..marker_off + 4].copy_from_slice(&[10, 20, 30, 255]);
    let big_png = encode_png(&PngImage {
        width: big_w,
        height: big_h,
        color_type: 6,
        bpp: 4,
        pixels: big_pixels,
    })
    .unwrap();
    let fitted = fit_png(&big_png, 1600).unwrap();
    assert_eq!(json!(fitted.width), gt["fit_png"]["fitted_width"]);
    assert_eq!(json!(fitted.height), gt["fit_png"]["fitted_height"]);
    let fitted_dec = decode_png(&fitted.image).unwrap();
    let fpx = |x: u32, y: u32| -> Value {
        let i = ((y * fitted.width + x) * 4) as usize;
        json!([
            fitted_dec.pixels[i],
            fitted_dec.pixels[i + 1],
            fitted_dec.pixels[i + 2],
            fitted_dec.pixels[i + 3]
        ])
    };
    assert_eq!(fpx(800, 400), gt["fit_png"]["marker_pixel_800_400"]);
    assert_eq!(fpx(0, 0), gt["fit_png"]["background_pixel_0_0"]);

    // 2. annotatePng with 2 overlapping marks (#1 and #12) verifying outline, rim, fill, glyph, and horizontal collision nudging
    let w = 160u32;
    let h = 100u32;
    let blank = encode_png(&PngImage {
        width: w,
        height: h,
        color_type: 6,
        bpp: 4,
        pixels: vec![255u8; (w * h * 4) as usize],
    })
    .unwrap();
    let marks = [
        SomMark {
            mark: 1,
            bounds: SomBounds {
                x: 30.0,
                y: 40.0,
                width: 60.0,
                height: 24.0,
            },
        },
        SomMark {
            mark: 12,
            bounds: SomBounds {
                x: 30.0,
                y: 40.0,
                width: 80.0,
                height: 24.0,
            },
        },
    ];
    let annotated = annotate_png(&blank, &marks).unwrap();
    let dec = decode_png(&annotated).unwrap();
    for (sample_name, sample) in gt["annotate_png"]["sampled_pixels"].as_object().unwrap() {
        let x = sample["x"].as_u64().unwrap() as u32;
        let y = sample["y"].as_u64().unwrap() as u32;
        let i = ((y * w + x) * 4) as usize;
        let actual = json!([
            dec.pixels[i],
            dec.pixels[i + 1],
            dec.pixels[i + 2],
            dec.pixels[i + 3]
        ]);
        assert_eq!(
            actual, sample["rgba"],
            "pixel mismatch on {sample_name} at ({x}, {y})"
        );
    }
}

#[test]
fn task_context_capsule_json_shape_and_utf16_compact_bounds() {
    let mut ctx = TaskContext::new();
    let initial = ctx.command(&json!({"operation": "read"}), "default").unwrap();
    // Initial capsule omits recovery_note (undefined in JS) while emitting null for window_id / last_observation / unresolved_action
    assert!(initial.get("recovery_note").is_none());
    assert!(initial.get("window_id").unwrap().is_null());
    assert!(initial.get("last_observation").unwrap().is_null());
    assert!(initial.get("unresolved_action").unwrap().is_null());

    // Compact bounds UTF-16 code units (400 / 160 / 300) and keeps last 3 verified conditions
    let long_goal = "g".repeat(900);
    let constraints: Vec<Value> = (0..10)
        .map(|i| Value::String(format!("{i}:{}", "c".repeat(220))))
        .collect();
    let long_next = "n".repeat(600);
    ctx.command(
        &json!({
            "operation": "update",
            "goal": long_goal,
            "constraints": constraints,
            "next_step": long_next
        }),
        "default",
    )
    .unwrap();
    for i in 0..6 {
        ctx.record(
            "act",
            &json!({"action": "click", "ref": format!("@r{i}")}),
            &Ok(json!({"verification": "passed"})),
        );
    }
    let compacted = ctx
        .command(&json!({"operation": "compact"}), "default")
        .unwrap();
    assert_eq!(compacted["goal"].as_str().unwrap().len(), 400);
    assert_eq!(compacted["next_step"].as_str().unwrap().len(), 300);
    assert_eq!(compacted["constraints"].as_array().unwrap().len(), 8);
    assert_eq!(compacted["verified_conditions"].as_array().unwrap().len(), 3);
    assert_eq!(compacted["verified_conditions"][0]["ref"], "@r3");

    // Invalidate strips live `ref` and marks historical=true
    ctx.invalidate();
    let after_inv = ctx.command(&json!({"operation": "read"}), "default").unwrap();
    assert!(after_inv["verified_conditions"][0].get("ref").is_none());
    assert_eq!(after_inv["verified_conditions"][0]["historical"], true);
}
