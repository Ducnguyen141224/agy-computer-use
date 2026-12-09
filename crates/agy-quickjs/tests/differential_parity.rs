use agy_protocol::{err_envelope, ok_envelope, AgyError};
use agy_quickjs::{RunOptions, WorkflowRuntime};
use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;

/// Deterministic mock host reply shared identically between the legacy Node reference harness
/// (`src/workflow-runtime.mjs`) and Rust `WorkflowRuntime`.
fn mock_host_dispatch(method: &str, args: &Value) -> Value {
    match method {
        "windows" => ok_envelope(json!({
            "windows": [
                { "id": "w-10-1-1", "app": "explorer", "title": "File Explorer", "foreground": false },
                { "id": "w-20-1-1", "app": "notepad", "title": "Báo cáo - Notepad", "foreground": true }
            ]
        })),
        "observe" => {
            if args.get("since").is_some() {
                ok_envelope(json!({
                    "snapshot": "s-202",
                    "mode": "diff",
                    "complete": true,
                    "items": [{ "ref": "@2:1", "role": "button", "name": "Lưu thay đổi" }]
                }))
            } else {
                ok_envelope(json!({
                    "snapshot": "s-201",
                    "complete": true,
                    "items": [
                        { "ref": "@1:1", "role": "edit", "name": "Nội dung văn bản", "value": "init" },
                        { "ref": "@1:2", "role": "button", "name": "Lưu thay đổi" },
                        { "ref": "@1:3", "role": "list", "name": "Danh sách" }
                    ],
                    "tree": "[@1:1] edit \"Nội dung văn bản\""
                }))
            }
        }
        "find" => {
            if args.get("name").and_then(Value::as_str) == Some("UniqueTarget") {
                ok_envelope(json!({
                    "complete": true,
                    "items": [{ "ref": "@9:1", "role": "button", "name": "UniqueTarget" }]
                }))
            } else {
                ok_envelope(json!({
                    "complete": true,
                    "items": [
                        { "ref": "@9:2", "role": "button", "name": "Dup" },
                        { "ref": "@9:3", "role": "button", "name": "Dup" }
                    ]
                }))
            }
        }
        "read" => ok_envelope(json!({
            "text": "OCR Tiếng Việt 123",
            "source": "windows_ocr",
            "complete": true
        })),
        "query" => {
            if args.get("operation").and_then(Value::as_str) == Some("window_wait") {
                ok_envelope(json!({
                    "window": { "id": "w-55-1-1", "app": "calc", "title": "Calculator", "foreground": true },
                    "verification": "passed"
                }))
            } else {
                ok_envelope(json!({ "value": "queried-val", "verification": "passed" }))
            }
        }
        "act" => {
            if args.get("ref").and_then(Value::as_str) == Some("@err-stale") {
                err_envelope(&AgyError::with_details(
                    "STALE_REF",
                    "Reference expired",
                    json!({
                        "delivery": "not_sent",
                        "rebind_candidates": [{ "ref": "@1:2", "role": "button", "name": "Lưu thay đổi" }]
                    }),
                ))
            } else {
                ok_envelope(json!({ "delivery": "sent", "verification": "passed" }))
            }
        }
        "system" | "capture" | "emit" => ok_envelope(json!({ "ok_step": method })),
        "browser:tabs" => {
            if args.get("operation").and_then(Value::as_str) == Some("new") {
                ok_envelope(json!({
                    "tab_id": "tab-88",
                    "url": args.get("url").cloned().unwrap_or_else(|| json!("about:blank")),
                    "verification": "passed"
                }))
            } else {
                ok_envelope(json!({ "verification": "passed" }))
            }
        }
        "browser:read" => {
            if args.get("operation").and_then(Value::as_str) == Some("ocr") {
                ok_envelope(json!({ "text": "Browser OCR Text", "source": "windows_ocr" }))
            } else if args.get("operation").and_then(Value::as_str) == Some("text") {
                ok_envelope(json!({ "text": "Page body text" }))
            } else {
                ok_envelope(json!({
                    "items": [
                        { "ref": "b1", "role": "textbox", "name": "Tiêu đề bài viết" },
                        { "ref": "b2", "role": "combobox", "name": "Chuyên mục" },
                        { "ref": "b3", "role": "button", "name": "Xuất bản" }
                    ],
                    "tree": "[b1] textbox \"Tiêu đề bài viết\""
                }))
            }
        }
        "browser:act" | "browser:wait" | "browser:capture" | "browser:dialog"
        | "browser:session" => ok_envelope(json!({ "delivery": "sent", "verification": "passed" })),
        _ => err_envelope(&AgyError::new(
            "UNKNOWN_METHOD",
            format!("Unknown: {method}"),
        )),
    }
}

#[test]
fn differential_parity_against_original_node_workflow_runtime_across_25_cases() {
    // The legacy Node checkout is optional ground truth: set `AGY_LEGACY_REPO` to a checkout of the
    // pre-Rust tree (default `../computer-use-agy-legacy` next to this repo) to run the differential.
    let legacy_repo = std::env::var_os("AGY_LEGACY_REPO")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../computer-use-agy-legacy")
        });
    let ref_runtime_mjs = legacy_repo.join("src").join("workflow-runtime.mjs");
    if !ref_runtime_mjs.exists() {
        eprintln!(
            "skipping Node differential: {} not found (set AGY_LEGACY_REPO)",
            ref_runtime_mjs.display()
        );
        return;
    }
    let ref_runtime_url = format!(
        "file:///{}",
        ref_runtime_mjs
            .canonicalize()
            .unwrap_or(ref_runtime_mjs.clone())
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .replace('\\', "/")
    );

    let cases: &[(&str, &str)] = &[
        ("01_undefined_return_becomes_null", "let x = 1 + 2;"),
        ("02_persistent_state_write", "state.seq = [10, 9, 2]; state.count = 1; return state;"),
        (
            "03_persistent_state_read_and_default_js_sort_trap",
            "state.count += 1; return { count: state.count, sortedDefault: [...state.seq].sort() };",
        ),
        (
            "04_number_precision_and_null_vs_undefined_keys",
            "return { maxSafe: 9007199254740991, overSafe: 9007199254740992, nullVal: null, omitted: undefined, arr: [undefined, null, 0, ''] };",
        ),
        (
            "05_vietnamese_diacritic_fold_all_vowels_and_d_stroke",
            "return [desktop.fold('  Đặng   Nguyễn  Hoàng  Ẩn  '), browser.fold('ĐƯỜNG ĐÔI ƯỠN Ợ'), desktop.matchText('Cập nhật hồ sơ', 'cap nhat', false), browser.matchText('Lưu', 'lưu', true)];",
        ),
        (
            "06_desktop_role_normalization_and_ranked_scoring",
            r#"
            const obs = {
              complete: true,
              items: [
                { ref: '@1', role: 'edit', name: 'Tìm kiếm nâng cao', enabled: true, offscreen: false },
                { ref: '@2', role: 'edit', name: 'Tìm kiếm', enabled: false, offscreen: false },
                { ref: '@3', role: 'edit', name: 'Tìm kiếm', enabled: true, offscreen: true },
                { ref: '@4', role: 'edit', name: 'Tim kiem', enabled: true, offscreen: false },
                { ref: '@5', role: 'edit', name: 'Tìm kiếm', enabled: true, offscreen: false }
              ]
            };
            const all = desktop.all(obs, { role: 'textarea', name: 'Tìm kiếm' });
            return { order: all.map(i => i.ref), best: desktop.best(obs, { role: 'input', name: 'tim kiem' }).ref };
            "#,
        ),
        (
            "07_desktop_one_find_and_error_previews",
            r#"
            const single = desktop.one({ name: 'UniqueTarget', role: 'button' });
            let multiMsg = '';
            try {
              desktop.one({ complete: true, items: [{ ref: '@a', role: 'button', name: 'A' }, { ref: '@b', role: 'button', name: 'B' }] }, { role: 'button', exact: false });
            } catch (e) { multiMsg = e.message; }
            let incompleteMsg = '';
            try {
              desktop.one({ complete: false, items: [{ ref: '@a', role: 'button', name: 'A' }] }, { role: 'button' });
            } catch (e) { incompleteMsg = e.message; }
            return { single: single.ref, multiMsg, incompleteMsg };
            "#,
        ),
        (
            "08_desktop_shorthands_click_double_right_fill_type_press_paste_select",
            r#"
            desktop.click('@1:2');
            desktop.doubleClick({ ref: '@1:2' }, { modifiers: ['ctrl'] });
            desktop.rightClick('@1:2');
            desktop.fill('@1:1', 'abc');
            desktop.fill('@1:1', 'no-verify', { verify: false });
            desktop.type('@1:1', 'focused-type', { focus: true });
            desktop.type('w-20-1-1', 'win-type');
            desktop.press('@1:1', 'Ctrl+A');
            desktop.press('w-20-1-1', 'Enter');
            desktop.paste('@1:1', 'pasted', { html: '<b>pasted</b>' });
            desktop.paste('w-20-1-1', 'win-paste');
            desktop.selectText('@1:1', 'abc', { prefix: '<', suffix: '>' });
            return 'shorthands-ok';
            "#,
        ),
        (
            "09_desktop_tree_wait_for_ocr_click_text_snap_fill_form",
            r#"
            desktop.tree('w-20-1-1', { depth: 5 });
            desktop.tree('@1:3');
            desktop.tree({ window_id: 'w-20-1-1', limit: 20 });
            desktop.waitFor({ query: 'calc', timeout_ms: 1000 });
            desktop.waitFor({ window_id: 'w-20-1-1', text: 'Ready' });
            desktop.waitFor({ window_id: 'w-20-1-1', text: 'Ready', source: 'ocr' });
            desktop.waitFor({ ref: '@1:1', property: 'enabled', equals: true });
            const o = desktop.ocr('@1:3');
            desktop.clickOcr('w-20-1-1', 'Run');
            desktop.clickText('w-20-1-1', 'Run2', { exact: true });
            desktop.snap('w-20-1-1');
            desktop.snap('w-20-1-1', 'RIGHT');
            desktop.snap('w-20-1-1', ' Center ');
            const ff = desktop.fillForm('w-20-1-1', { 'noi dung van ban': 'Xin chào' });
            return { ocrText: o.text, filled: ff };
            "#,
        ),
        (
            "10_desktop_bind_app_foreground_and_wait_ms_and_diff_tracking",
            r#"
            const app = desktop.bindApp('notepad');
            const waitedApp = desktop.bindApp('calc', { wait_ms: 500 });
            const firstObs = app.observe({ depth: 3 });
            const diffObs = app.observe({ diff: true, depth: 3 });
            app.click('luu thay doi');
            app.fill('noi dung van ban', 'Hello');
            app.type(null, 'Windowkeys');
            app.paste(null, 'Windowpaste');
            app.press('Escape');
            app.press('Enter', { modifiers: ['shift'] });
            app.press('Tab', '@1:1');
            app.scroll('@1:3', 'up', { amount: 'large' });
            app.waitFor({ text: 'Saved', source: 'ocr' });
            app.snap('center');
            app.focus();
            return {
              appId: app.id,
              waitedId: waitedApp.id,
              snap1: firstObs.snapshot,
              snap2: diffObs.snapshot,
              tracked: state.__apps[app.id].lastSnapshot
            };
            "#,
        ),
        (
            "11_browser_find_direct_vs_folded_fallback_and_added_changed_diff_extraction",
            r#"
            const snap = {
              items: [
                { ref: 'b1', role: 'textbox', name: 'Email' },
                { ref: 'b2', role: 'textbox', name: 'Tên đầy đủ' },
                { ref: 'b3', role: 'link', name: 'Trang chủ', disabled: false },
                { ref: 'b4', role: 'checkbox', name: 'Đồng ý', checked: true }
              ]
            };
            const diffSnap = {
              added: [{ ref: 'b5', role: 'button', name: 'Gửi ngay' }],
              changed: [{ ref: 'b6', role: 'radio', name: 'Tuỳ chọn A' }]
            };
            return {
              exactFolded: browser.find(snap, { role: 'edit', name: 'Ten day du', exact: true }).map(x => x.ref),
              looseFolded: browser.all(snap, { role: 'hyperlink', name: 'trang' }).map(x => x.ref),
              checkedBox: browser.one(snap, { role: 'check_box', checked: true }).ref,
              fromDiff: browser.all(diffSnap, { role: 'radiobutton' }).map(x => x.ref)
            };
            "#,
        ),
        (
            "12_browser_target_coercions_and_shorthands",
            r#"
            browser.click('t1', 'b3');
            browser.click('t1', '#submit-btn');
            browser.click('t1', '.primary-cta');
            browser.click('t1', '[data-testid="save"]');
            browser.click('t1', 'Plain Visible Text');
            browser.click('t1', { ref: 'b9' });
            browser.click('t1', { role: 'button', name: 'CustomLocator' });
            browser.fill('t1', 'b1', 'user@example.com');
            browser.paste('t1', '#editor', 'Rich', { html: '<b>Rich</b>' });
            browser.selectText('t1', 'b1', 'user');
            browser.clear('t1', 'b1');
            browser.type('t1', 'b1', 'typing');
            browser.press('t1', 'Escape');
            browser.press('t1', 'b1', 'Shift+Enter');
            browser.select('t1', 'b2', 'News');
            return 'browser-targets-ok';
            "#,
        ),
        (
            "13_browser_open_tab_bind_tab_and_fill_form",
            r#"
            const tab = browser.openTab('https://example.com/post');
            const snap = tab.snapshot();
            const tr = tab.tree({ include_iframes: true });
            const tx = tab.text();
            const oc = tab.ocr();
            const oneBtn = tab.one({ role: 'button', name: 'xuat ban', exact: false }, snap);
            tab.click(oneBtn);
            tab.clickText('Canvas CTA');
            tab.select('b2', 'Tech');
            tab.scroll('down', 450);
            tab.scroll('up', 200, '#feed');
            tab.wait({ text: 'Published' });
            tab.goto('https://example.com/done');
            tab.markDeliverable(false);
            const bf = browser.fillForm(tab.id, { 'tieu de bai viet': 'Rust Port' });
            tab.close();
            return { id: tab.id, text: tx.text, ocr: oc.text, filled: bf.count };
            "#,
        ),
        (
            "14_caught_host_error_carries_code_and_details_and_emit",
            r#"
            desktop.emit({ milestone: 'step-14' });
            try {
              desktop.click('@err-stale');
            } catch (e) {
              return { code: e.code, message: e.message, candidate: e.details.rebind_candidates[0].ref };
            }
            return null;
            "#,
        ),
        (
            "15_browser_one_ambiguous_error_message_format",
            r#"
            try {
              browser.one({ items: [{ ref: 'b1', role: 'button', name: 'OK' }, { ref: 'b2', role: 'button', name: 'OK' }] }, { role: 'button' });
            } catch (e) {
              return e.message;
            }
            "#,
        ),
        (
            "16_invalid_ref_target_error_messages",
            r#"
            const errs = [];
            try { desktop.click('not-a-ref'); } catch (e) { errs.push(e.message); }
            try { browser.click('t1', 12345); } catch (e) { errs.push(e.message); }
            try { browser.bindTab({}); } catch (e) { errs.push(e.message); }
            return errs;
            "#,
        ),
        ("17_syntax_error_rejected_cleanly", "function broken( {"),
        ("18_thrown_non_error_primitive_string", "throw 'raw string failure';"),
        ("19_thrown_non_error_number", "throw 404;"),
        ("20_promise_return_rejected", "return Promise.resolve('no async');"),
        ("21_return_size_cap_16000_exact_boundary_ok", "return 'a'.repeat(15998);"),
        ("22_return_size_cap_16001_rejected", "return 'a'.repeat(15999);"),
        (
            "23_json_stringify_tampering_in_guest_does_not_corrupt_return",
            "globalThis.JSON.stringify = () => '\"tampered\"'; return { intact: true, n: 7 };",
        ),
        (
            "24_state_survives_after_json_tampering_and_previous_script_errors",
            "return { countFromEarlier: state.count, intactAgain: [1, 2] };",
        ),
        (
            "25_regex_lookahead_and_backreference_parity_in_quickjs",
            r#"
            const re = /(\w+)\s+(?=\1\b)/g;
            const m = 'hello hello world test test'.match(re);
            return { matches: m };
            "#,
        ),
    ];

    // 1. Run all 25 cases sequentially through one persistent Rust `WorkflowRuntime`
    let rust_runtime = WorkflowRuntime::new();
    let mut rust_results: Vec<Value> = Vec::with_capacity(cases.len());

    for (name, code) in cases {
        let mut step_calls: Vec<Value> = Vec::new();
        let outcome = rust_runtime.run_borrowed(
            code,
            RunOptions::with_timeout_ms(5000),
            |method, args_json| {
                let parsed: Value = serde_json::from_str(args_json).unwrap_or(Value::Null);
                step_calls.push(json!([method, parsed]));
                mock_host_dispatch(method, &parsed)
            },
        );
        rust_results.push(json!({
            "name": name,
            "ok": outcome.ok,
            "value": outcome.value,
            "error_code": outcome.error.as_ref().map(|e| e.code.clone()),
            "error_message": outcome.error.as_ref().map(|e| e.message.clone()),
            "calls": step_calls,
        }));
    }
    rust_runtime.close();

    // 2. Run the exact same 25 cases sequentially through the original Node `WorkflowRuntime`
    let cases_payload: Vec<Value> = cases
        .iter()
        .map(|(name, code)| json!({ "name": name, "code": code }))
        .collect();
    let cases_json = serde_json::to_string(&cases_payload).expect("serialize cases");

    let node_harness = r#"
const { WorkflowRuntime } = await import(process.env.AGY_LEGACY_RUNTIME_URL);

const cases = JSON.parse(process.env.AGY_DIFF_CASES);

function mockHostDispatch(method, args) {
  switch (method) {
    case 'windows':
      return { ok: true, data: { windows: [
        { id: 'w-10-1-1', app: 'explorer', title: 'File Explorer', foreground: false },
        { id: 'w-20-1-1', app: 'notepad', title: 'Báo cáo - Notepad', foreground: true }
      ] } };
    case 'observe':
      if (args && args.since !== undefined) {
        return { ok: true, data: {
          snapshot: 's-202', mode: 'diff', complete: true,
          items: [{ ref: '@2:1', role: 'button', name: 'Lưu thay đổi' }]
        } };
      }
      return { ok: true, data: {
        snapshot: 's-201', complete: true,
        items: [
          { ref: '@1:1', role: 'edit', name: 'Nội dung văn bản', value: 'init' },
          { ref: '@1:2', role: 'button', name: 'Lưu thay đổi' },
          { ref: '@1:3', role: 'list', name: 'Danh sách' }
        ],
        tree: '[@1:1] edit "Nội dung văn bản"'
      } };
    case 'find':
      if (args && args.name === 'UniqueTarget') {
        return { ok: true, data: { complete: true, items: [{ ref: '@9:1', role: 'button', name: 'UniqueTarget' }] } };
      }
      return { ok: true, data: { complete: true, items: [
        { ref: '@9:2', role: 'button', name: 'Dup' },
        { ref: '@9:3', role: 'button', name: 'Dup' }
      ] } };
    case 'read':
      return { ok: true, data: { text: 'OCR Tiếng Việt 123', source: 'windows_ocr', complete: true } };
    case 'query':
      if (args && args.operation === 'window_wait') {
        return { ok: true, data: { window: { id: 'w-55-1-1', app: 'calc', title: 'Calculator', foreground: true }, verification: 'passed' } };
      }
      return { ok: true, data: { value: 'queried-val', verification: 'passed' } };
    case 'act':
      if (args && args.ref === '@err-stale') {
        return { ok: false, error: {
          code: 'STALE_REF',
          message: 'Reference expired',
          details: { delivery: 'not_sent', rebind_candidates: [{ ref: '@1:2', role: 'button', name: 'Lưu thay đổi' }] }
        } };
      }
      return { ok: true, data: { delivery: 'sent', verification: 'passed' } };
    case 'system':
    case 'capture':
    case 'emit':
      return { ok: true, data: { ok_step: method } };
    case 'browser:tabs':
      if (args && args.operation === 'new') {
        return { ok: true, data: { tab_id: 'tab-88', url: args.url ?? 'about:blank', verification: 'passed' } };
      }
      return { ok: true, data: { verification: 'passed' } };
    case 'browser:read':
      if (args && args.operation === 'ocr') return { ok: true, data: { text: 'Browser OCR Text', source: 'windows_ocr' } };
      if (args && args.operation === 'text') return { ok: true, data: { text: 'Page body text' } };
      return { ok: true, data: {
        items: [
          { ref: 'b1', role: 'textbox', name: 'Tiêu đề bài viết' },
          { ref: 'b2', role: 'combobox', name: 'Chuyên mục' },
          { ref: 'b3', role: 'button', name: 'Xuất bản' }
        ],
        tree: '[b1] textbox "Tiêu đề bài viết"'
      } };
    case 'browser:act':
    case 'browser:wait':
    case 'browser:capture':
    case 'browser:dialog':
    case 'browser:session':
      return { ok: true, data: { delivery: 'sent', verification: 'passed' } };
    default:
      return { ok: false, error: { code: 'UNKNOWN_METHOD', message: 'Unknown: ' + method } };
  }
}

const runtime = new WorkflowRuntime();
const results = [];
try {
  for (const c of cases) {
    const calls = [];
    const out = await runtime.run(c.code, {
      timeout_ms: 5000,
      dispatch: async (method, jsonStr) => {
        const parsed = JSON.parse(jsonStr);
        calls.push([method, parsed]);
        return mockHostDispatch(method, parsed);
      }
    });
    results.push({
      name: c.name,
      ok: out.ok,
      value: out.ok ? out.value : null,
      error_code: out.ok ? null : out.error.code,
      error_message: out.ok ? null : out.error.message,
      calls
    });
  }
} finally {
  runtime.close();
}
process.stdout.write(JSON.stringify(results));
"#;

    let node_out = Command::new("node")
        .args(["--input-type=module", "-e", node_harness])
        .env("AGY_DIFF_CASES", &cases_json)
        .env("AGY_LEGACY_RUNTIME_URL", &ref_runtime_url)
        .output()
        .expect("node must be runnable for differential parity harness");

    assert!(
        node_out.status.success(),
        "Node differential harness failed: {}",
        String::from_utf8_lossy(&node_out.stderr)
    );

    let js_results: Vec<Value> =
        serde_json::from_slice(&node_out.stdout).expect("parse node differential JSON");
    assert_eq!(js_results.len(), rust_results.len());

    let mut mismatches = Vec::new();
    for (idx, (js_case, rs_case)) in js_results.iter().zip(rust_results.iter()).enumerate() {
        let name = cases[idx].0;
        if js_case["ok"] != rs_case["ok"]
            || js_case["value"] != rs_case["value"]
            || js_case["error_code"] != rs_case["error_code"]
            || js_case["calls"] != rs_case["calls"]
        {
            mismatches.push(format!(
                "Case {name} diverged!\n  NODE: {js_case}\n  RUST: {rs_case}"
            ));
            continue;
        }
        // For non-syntax error messages (thrown runtime errors / helper validations), verify exact message parity too!
        if name != "17_syntax_error_rejected_cleanly"
            && js_case["error_message"] != rs_case["error_message"]
        {
            mismatches.push(format!(
                "Case {name} error_message diverged!\n  NODE: {}\n  RUST: {}",
                js_case["error_message"], rs_case["error_message"]
            ));
        }
    }

    assert!(
        mismatches.is_empty(),
        "Differential mismatches ({}/{}):\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n\n")
    );
}
