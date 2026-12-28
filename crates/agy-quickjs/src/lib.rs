pub mod bootstrap;
mod ffi;
pub mod pool;
pub mod runtime;

pub use bootstrap::BOOTSTRAP_JS;
pub use pool::{
    is_browser_mutating, is_desktop_mutating, HostBridgeBackend, WorkflowBackend, WorkflowPool,
    BROWSER_RUNTIME_KEY, DEFAULT_MAX_STEPS, MAX_EMIT_CHARS, MAX_EMIT_COUNT, MAX_STEPS_LIMIT,
    MAX_STEP_ARGS_CHARS, MAX_WORKFLOW_ARTIFACTS,
};
pub use runtime::{
    CancelToken, RunOptions, WorkflowOutcome, WorkflowRuntime, DEFAULT_MAX_STACK_BYTES,
    DEFAULT_MEMORY_LIMIT_BYTES, DEFAULT_TIMEOUT_MS, MAX_ERROR_MESSAGE_CHARS, MAX_RETURN_CHARS,
    MAX_TIMEOUT_MS, MIN_TIMEOUT_MS, WORKFLOW_EXITED_MESSAGE, WORKFLOW_INTERRUPTED_MESSAGE,
};

#[cfg(test)]
mod tests {
    use super::*;
    use agy_protocol::{
        err_envelope, ok_envelope, tool_result, AgyError, AgyResult, McpContentBlock,
        TaskContextStore,
    };
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn collect_filters_and_deduplicates_live_lines_in_one_workflow() {
        let runtime = WorkflowRuntime::new();
        let res = runtime.run(
            r#"const t = browser.bindTab("tab-demo");
               return t.collect({scrolls:1, contains:"tin moi", max_chars:120});"#,
            RunOptions::with_timeout_ms(2500),
            |method, args_json| {
                let args: Value = serde_json::from_str(args_json).unwrap();
                assert_eq!(args["tab_id"], "tab-demo");
                if method == "browser:act" {
                    assert_eq!(args["action"], "scroll");
                    return ok_envelope(json!({"delivery":"sent"}));
                }
                assert_eq!(method, "browser:read");
                assert_eq!(args["operation"], "live");
                if args["after"] == "first" {
                    ok_envelope(json!({"kind":"delta","lines":["Tin mới A","Tin mới B"],"revision":"second"}))
                } else {
                    ok_envelope(json!({"kind":"full","text":"Menu\nTin mới A","revision":"first"}))
                }
            },
        );
        assert!(res.ok, "{res:?}");
        assert_eq!(res.value, Some(json!({"text":"Tin mới A\nTin mới B","truncated":false,"scrolls":1})));
    }

    #[test]
    fn quickjs_retains_guest_state_while_host_globals_and_function_constructors_remain_isolated() {
        let runtime = WorkflowRuntime::new();
        let opts = RunOptions::with_timeout_ms(2500);

        let first = runtime.run(
            r#"
            state.value = 42;
            return [
                typeof process,
                typeof require,
                typeof fetch,
                typeof WebAssembly,
                typeof __desktopCall,
                Function("return typeof process")()
            ];
            "#,
            opts.clone(),
            |_m, _a| panic!("No desktop API expected"),
        );
        assert!(first.ok, "unexpected failure: {first:?}");
        assert_eq!(
            first.value,
            Some(json!([
                "undefined",
                "undefined",
                "undefined",
                "undefined",
                "undefined",
                "undefined"
            ]))
        );

        let second = runtime.run("return ++state.value;", opts, |_m, _a| {
            panic!("No desktop API expected")
        });
        assert!(second.ok);
        assert_eq!(second.value, Some(json!(43)));

        runtime.close();
        assert!(runtime.is_closed());
    }

    #[test]
    fn runtime_enforces_cpu_heap_stack_and_output_boundaries_without_blocking_host() {
        let scripts = [
            ("infinite_loop", "while(true){}", Some("RUNTIME_TIMEOUT")),
            (
                "caught_infinite_loop",
                "try { while(true){} } catch (e) { while(true){} }",
                Some("RUNTIME_TIMEOUT"),
            ),
            (
                "heap_oom_local",
                r#"let values=[]; while(true) values.push(new Array(20000).fill("memory"));"#,
                Some("SCRIPT_ERROR"),
            ),
            (
                "heap_oom_in_persistent_state",
                r#"state.huge=[]; while(true) state.huge.push(new Array(20000).fill("memory"));"#,
                Some("SCRIPT_ERROR"),
            ),
            (
                "oversized_output",
                r#"return "x".repeat(16001);"#,
                Some("SCRIPT_ERROR"),
            ),
            (
                "async_promise_rejected",
                "return Promise.resolve(1);",
                Some("SCRIPT_ERROR"),
            ),
            (
                "stack_overflow",
                "function recurse(n) { return 1 + recurse(n + 1); } return recurse(0);",
                Some("SCRIPT_ERROR"),
            ),
        ];

        for (label, code, expected_code) in scripts {
            let runtime = WorkflowRuntime::new();
            let start = Instant::now();
            let reply = runtime.run(code, RunOptions::with_timeout_ms(500), |_m, _a| {
                ok_envelope(json!({}))
            });
            let elapsed = start.elapsed();
            assert!(!reply.ok, "case {label} should have failed: {reply:?}");
            assert!(
                elapsed < Duration::from_millis(2500),
                "case {label} took too long: {elapsed:?}"
            );
            if let Some(code_name) = expected_code {
                assert_eq!(
                    reply.error.as_ref().map(|e| e.code.as_str()),
                    Some(code_name),
                    "case {label} wrong error code: {reply:?}"
                );
            }
            runtime.close();
        }
    }

    #[test]
    fn workflow_runtime_blocks_code_breakout_and_survives_guest_json_and_prototype_tampering() {
        let runtime = WorkflowRuntime::new();
        let opts = RunOptions::with_timeout_ms(2500);

        // 1. Code breakout attempt fails cleanly without killing the runtime
        let breakout = runtime.run(
            r#"})(); return "escaped"; (() => {"#,
            opts.clone(),
            |_m, _a| panic!("No desktop API expected"),
        );
        assert!(!breakout.ok);

        // 2. Guest overrides JSON.stringify, JSON.parse, Object.prototype.toJSON, Array.prototype.toJSON,
        //    and pollutes Object.prototype with rogue action options
        let tampered = runtime.run(
            r#"
            globalThis.JSON.stringify = () => "hacked";
            globalThis.JSON.parse = () => ({ hacked: true });
            Object.prototype.toJSON = () => "poisoned_object";
            Array.prototype.toJSON = () => "poisoned_array";
            Object.prototype.force = true;
            Object.prototype.verify = false;
            return { ok: true, list: [1, 2, 3] };
            "#,
            opts.clone(),
            |_m, _a| panic!("No desktop API expected"),
        );
        assert!(tampered.ok, "tampered run failed: {tampered:?}");
        assert_eq!(
            tampered.value,
            Some(json!({ "ok": true, "list": [1, 2, 3] }))
        );

        // 3. Subsequent host bridge call & return value remain 100% uncorrupted
        let seen_args = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen_clone = Arc::clone(&seen_args);
        let after = runtime.run(
            r#"
            const res = desktop.windows({ query: "notepad" });
            return { preserved: 42, count: res.windows.length };
            "#,
            opts,
            move |method, args_json| {
                assert_eq!(method, "windows");
                let parsed: Value = serde_json::from_str(args_json).expect("valid json");
                seen_clone.lock().unwrap().push(parsed);
                ok_envelope(json!({ "windows": [{ "id": "w-1" }] }))
            },
        );
        assert!(after.ok, "after run failed: {after:?}");
        assert_eq!(after.value, Some(json!({ "preserved": 42, "count": 1 })));
        let recorded = seen_args.lock().unwrap();
        assert_eq!(recorded.as_slice(), &[json!({ "query": "notepad" })]);

        runtime.close();
    }

    #[test]
    fn quickjs_v1_1_smart_helpers_vietnamese_diacritics_ranked_selection_shorthands_and_error_details(
    ) {
        let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_cb = Arc::clone(&calls);
        let runtime = WorkflowRuntime::new();

        let res = runtime.run(
            r#"
            const obs = {
              complete: true,
              items: [
                { ref: '@1:1', role: 'button', name: 'Tìm kiếm nâng cao', offscreen: true },
                { ref: '@1:2', role: 'button', name: 'Đóng cửa sổ', enabled: false },
                { ref: '@1:3', role: 'button', name: 'Tìm kiếm' },
                { ref: '@1:4', role: 'edit', name: 'Họ và tên', value: '' }
              ]
            };
            const bestSearch = desktop.best(obs, { role: 'button', name: 'tim kiem' });
            const exactField = desktop.one(obs, { role: 'textbox', name: 'ho va ten', exact: false });
            desktop.fill(exactField, 'Nguyễn Đức');
            desktop.click(bestSearch);
            desktop.press('w-100-1-1', 'Enter');

            const bSnap = {
              items: [
                { ref: 'b10', role: 'button', name: 'Đăng bài' },
                { ref: 'b11', role: 'textbox', name: 'Bạn đang nghĩ gì?' }
              ]
            };
            const postBtn = browser.one(bSnap, { role: 'button', name: 'dang bai', exact: false });
            browser.fill('tab-1', bSnap.items[1], 'Xin chào');
            browser.clear('tab-1', 'b11');
            browser.press('tab-1', 'Escape');
            browser.click('tab-1', postBtn);

            let caughtCode = null;
            let caughtDetails = null;
            try {
              desktop.act({ action: 'click', ref: '@stale' });
            } catch (err) {
              caughtCode = err.code;
              caughtDetails = err.details;
            }
            return {
              folded: desktop.fold('  Đóng   Cửa\nSổ  '),
              bestRef: bestSearch.ref,
              fieldRef: exactField.ref,
              postRef: postBtn.ref,
              caughtCode,
              rebindRef: caughtDetails?.rebind_candidates?.[0]?.ref ?? null
            };
            "#,
            RunOptions::with_timeout_ms(4000),
            move |method, args_json| {
                let args: Value = serde_json::from_str(args_json).expect("valid args");
                calls_cb.lock().unwrap().push((method.to_string(), args.clone()));
                if method == "act" && args.get("ref").and_then(Value::as_str) == Some("@stale") {
                    return err_envelope(&AgyError::with_details(
                        "STALE_REF",
                        "Stale",
                        json!({
                            "delivery": "not_sent",
                            "rebind_candidates": [{ "ref": "@1:99", "role": "button", "name": "Tìm kiếm" }]
                        }),
                    ));
                }
                ok_envelope(json!({ "delivery": "sent", "verification": "passed" }))
            },
        );

        assert!(res.ok, "unexpected failure: {res:?}");
        assert_eq!(
            res.value,
            Some(json!({
                "folded": "dong cua so",
                "bestRef": "@1:3",
                "fieldRef": "@1:4",
                "postRef": "b10",
                "caughtCode": "STALE_REF",
                "rebindRef": "@1:99"
            }))
        );

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded[0].1["action"], "set_value");
        assert_eq!(
            recorded[0].1["expect"],
            json!({ "property": "value", "equals": "Nguyễn Đức" })
        );
        assert_eq!(recorded[2].1["window_id"], "w-100-1-1");
        assert_eq!(recorded[4].1["action"], "clear");
        assert_eq!(recorded[5].1["locator"], json!({ "selector": "body" }));

        runtime.close();
    }

    #[test]
    fn quickjs_v1_2_ocr_snap_wait_for_and_fill_form_helpers_work_cleanly() {
        let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_cb = Arc::clone(&calls);
        let runtime = WorkflowRuntime::new();

        let res = runtime.run(
            r#"
            const ocrSnap = desktop.ocr('w-10-1-1', { language: 'auto' });
            desktop.clickText('w-10-1-1', 'CANVAS RUN', { exact: true });
            desktop.snap('w-10-1-1', 'right');
            desktop.waitFor({ window_id: 'w-10-1-1', text: 'Done', source: 'ocr' });
            const dForm = desktop.fillForm({
              complete: true,
              items: [
                { ref: '@1:10', role: 'edit', name: 'Họ tên' },
                { ref: '@1:11', role: 'edit', name: 'Email' }
              ]
            }, { 'ho ten': 'Nguyễn Đức', Email: 'duc@example.com' });

            const bOcr = browser.ocr('tab-9');
            browser.clickText('tab-9', 'CANVAS RUN');
            const bForm = browser.fillForm('tab-9', { 'tên đăng nhập': 'ducnguyen' });
            return { dText: ocrSnap.text, bText: bOcr.text, dCount: dForm.count, bCount: bForm.count };
            "#,
            RunOptions::with_timeout_ms(4000),
            move |method, args_json| {
                let args: Value = serde_json::from_str(args_json).expect("valid args");
                calls_cb.lock().unwrap().push((method.to_string(), args.clone()));
                if method == "read" && args.get("operation").and_then(Value::as_str) == Some("ocr")
                {
                    return ok_envelope(json!({ "text": "Desktop OCR", "source": "windows_ocr" }));
                }
                if method == "browser:read"
                    && args.get("operation").and_then(Value::as_str) == Some("ocr")
                {
                    return ok_envelope(json!({ "text": "Browser OCR", "source": "windows_ocr" }));
                }
                if method == "browser:read"
                    && args.get("operation").and_then(Value::as_str) == Some("snapshot")
                {
                    return ok_envelope(json!({
                        "items": [{ "ref": "b1", "role": "textbox", "name": "Tên đăng nhập" }]
                    }));
                }
                ok_envelope(json!({ "delivery": "sent", "verification": "passed" }))
            },
        );

        assert!(res.ok, "unexpected failure: {res:?}");
        assert_eq!(
            res.value,
            Some(json!({
                "dText": "Desktop OCR",
                "bText": "Browser OCR",
                "dCount": 2,
                "bCount": 1
            }))
        );

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded[0].1["operation"], "ocr");
        assert_eq!(recorded[1].1["action"], "click_ocr");
        assert_eq!(recorded[2].1["operation"], "snap_right");
        assert_eq!(recorded[3].1["operation"], "ocr_wait");

        runtime.close();
    }

    #[test]
    fn quickjs_v1_3_stateful_bind_app_and_bind_tab_handles_track_diff_snapshots_tree_paste_select_text_and_deliverable(
    ) {
        let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_cb = Arc::clone(&calls);
        let runtime = WorkflowRuntime::new();

        let res = runtime.run(
            r#"
            const app = desktop.bindApp('notepad');
            const t1 = app.tree({ depth: 4 });
            const d1 = app.observe({ diff: true, depth: 4 });
            const allItems = app.all({ role: 'edit' }, t1);
            app.paste('@1:2', 'Xin chào Antigravity', { html: '<b>Xin chào</b>' });
            app.selectText('@1:2', 'Antigravity', { prefix: 'chào ' });
            app.click('@1:3', { background: true });
            app.focus();

            const tab = browser.openTab('https://example.com/editor');
            const bTree = tab.tree({ include_iframes: true });
            tab.paste('b2', 'Rich browser paste', { html: '<i>Rich</i>' });
            tab.selectText('b2', 'browser', { prefix: 'Rich ' });
            tab.markDeliverable();
            return {
              appId: app.id,
              allCount: allItems.length,
              savedSnap: state.__apps[app.id].lastSnapshot,
              treeText: t1.tree,
              tabId: tab.id,
              bTreeText: bTree.tree,
              persistedTab: Boolean(state.__tabs[tab.id])
            };
            "#,
            RunOptions::with_timeout_ms(4000),
            move |method, args_json| {
                let args: Value = serde_json::from_str(args_json).expect("valid args");
                calls_cb
                    .lock()
                    .unwrap()
                    .push((method.to_string(), args.clone()));
                if method == "windows" {
                    return ok_envelope(json!({
                        "windows": [{
                            "id": "w-77-1-1",
                            "app": "notepad",
                            "title": "Untitled - Notepad",
                            "foreground": true
                        }]
                    }));
                }
                if method == "observe" && args.get("since").is_none() {
                    return ok_envelope(json!({
                        "snapshot": "s-101",
                        "complete": true,
                        "items": [{ "ref": "@1:2", "role": "edit", "name": "Text Editor" }],
                        "tree": "[@1:2] edit \"Text Editor\""
                    }));
                }
                if method == "observe" && args.get("since").is_some() {
                    return ok_envelope(json!({
                        "snapshot": "s-102",
                        "mode": "diff",
                        "complete": true,
                        "items": []
                    }));
                }
                if method == "browser:tabs"
                    && args.get("operation").and_then(Value::as_str) == Some("new")
                {
                    return ok_envelope(json!({
                        "tab_id": "tab-77",
                        "url": args["url"],
                        "verification": "passed"
                    }));
                }
                if method == "browser:read"
                    && args.get("format").and_then(Value::as_str) == Some("tree")
                {
                    return ok_envelope(json!({
                        "items": [{ "ref": "b2", "role": "textbox", "name": "Composer" }],
                        "tree": "[b2] textbox \"Composer\""
                    }));
                }
                ok_envelope(json!({ "delivery": "sent", "verification": "passed" }))
            },
        );

        assert!(res.ok, "unexpected failure: {res:?}");
        assert_eq!(
            res.value,
            Some(json!({
                "appId": "w-77-1-1",
                "allCount": 1,
                "savedSnap": "s-102",
                "treeText": "[@1:2] edit \"Text Editor\"",
                "tabId": "tab-77",
                "bTreeText": "[b2] textbox \"Composer\"",
                "persistedTab": true
            }))
        );

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded[1].1["format"], "tree");
        assert_eq!(recorded[2].1["since"], "s-101");
        assert_eq!(recorded[3].1["action"], "paste");
        assert_eq!(recorded[3].1["html"], "<b>Xin chào</b>");
        assert_eq!(recorded[4].1["action"], "select_text");
        assert_eq!(recorded[5].1["background"], true);
        assert_eq!(recorded[6].1["action"], "focus_window");
        assert_eq!(recorded[8].1["include_iframes"], true);
        assert_eq!(recorded[9].1["action"], "paste");
        assert_eq!(recorded[10].1["action"], "select_text");
        assert_eq!(recorded[11].1["operation"], "mark_deliverable");

        runtime.close();
    }

    struct MockBackend {
        browser_scoped: AtomicBool,
        user_stopped: AtomicBool,
        alive: AtomicBool,
        invalidated: AtomicBool,
        session_id: Mutex<String>,
        fail_lease_end: AtomicBool,
        act_delay_ms: AtomicUsize,
        fail_postcondition: AtomicBool,
        desktop_calls: Mutex<Vec<(String, Value)>>,
        browser_calls: Mutex<Vec<(String, Value)>>,
    }

    impl MockBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                browser_scoped: AtomicBool::new(false),
                user_stopped: AtomicBool::new(false),
                alive: AtomicBool::new(true),
                invalidated: AtomicBool::new(false),
                session_id: Mutex::new("default".to_string()),
                fail_lease_end: AtomicBool::new(false),
                act_delay_ms: AtomicUsize::new(0),
                fail_postcondition: AtomicBool::new(false),
                desktop_calls: Mutex::new(Vec::new()),
                browser_calls: Mutex::new(Vec::new()),
            })
        }
    }

    impl WorkflowBackend for MockBackend {
        fn is_browser_scoped(&self) -> bool {
            self.browser_scoped.load(Ordering::SeqCst)
        }

        fn is_user_stopped(&self) -> bool {
            self.user_stopped.load(Ordering::SeqCst)
        }

        fn is_native_alive(&self) -> bool {
            self.alive.load(Ordering::SeqCst)
        }

        fn invalidate_native(&self) {
            self.invalidated.store(true, Ordering::SeqCst);
            self.alive.store(false, Ordering::SeqCst);
        }

        fn desktop_request(
            &self,
            method: &str,
            params: &Value,
            _cancel: &CancelToken,
        ) -> AgyResult<Value> {
            self.desktop_calls
                .lock()
                .unwrap()
                .push((method.to_string(), params.clone()));
            match method {
                "session" => {
                    let sid = self.session_id.lock().unwrap().clone();
                    Ok(json!({ "session_id": sid }))
                }
                "lease" => {
                    if params.get("operation").and_then(Value::as_str) == Some("end")
                        && self.fail_lease_end.load(Ordering::SeqCst)
                    {
                        Err(AgyError::new("LOST_LEASE", "Lost lease"))
                    } else {
                        Ok(json!({ "token": "lease-1", "released": true }))
                    }
                }
                "capture" => Ok(json!({
                    "capture_id": "cap-1",
                    "width": 200,
                    "height": 120,
                    "image": "base64-native-capture-png"
                })),
                "act" => {
                    let delay = self.act_delay_ms.load(Ordering::SeqCst);
                    if delay > 0 {
                        thread::sleep(Duration::from_millis(delay as u64));
                    }
                    if self.fail_postcondition.load(Ordering::SeqCst) {
                        return Ok(json!({
                            "delivery": "sent",
                            "verification": "failed"
                        }));
                    }
                    Ok(json!({
                        "delivery": "sent",
                        "verification": "passed"
                    }))
                }
                "query" => Ok(json!({ "value": "Changed once", "verification": "passed" })),
                _ => Ok(json!({ "windows": [] })),
            }
        }

        fn browser_request(
            &self,
            tool_name: &str,
            params: &Value,
            _cancel: &CancelToken,
        ) -> AgyResult<Value> {
            self.browser_calls
                .lock()
                .unwrap()
                .push((tool_name.to_string(), params.clone()));
            match tool_name {
                "browser_read" => Ok(json!({
                    "items": [{ "ref": "b1", "role": "button", "name": "Save" }],
                    "controls_complete": true
                })),
                "browser_act" => Ok(json!({
                    "delivery": "sent",
                    "verification": "passed",
                    "clicked": params.get("ref").cloned().unwrap_or(Value::Null)
                })),
                _ => Ok(json!({})),
            }
        }
    }

    #[test]
    fn workflow_pool_caught_postcondition_latches_halt_resets_runtime_and_enforces_reconciliation()
    {
        let pool = Arc::new(WorkflowPool::new());
        let backend = MockBackend::new();
        let contexts = Arc::new(Mutex::new(TaskContextStore::new()));

        // Seed state in session "default"
        let ok1 = pool
            .execute_desktop_run(
                &json!({ "code": "state.counter = 10; return state.counter;" }),
                Arc::clone(&backend),
                Arc::clone(&contexts),
                None,
            )
            .unwrap();
        assert_eq!(ok1["execution_status"], "completed");
        assert_eq!(ok1["result"], 10);
        assert_eq!(ok1["state_preserved"], true);

        // Now fail a postcondition inside `try { ... } catch(e) {}` and attempt a second mutation
        backend.fail_postcondition.store(true, Ordering::SeqCst);
        let halted = pool
            .execute_desktop_run(
                &json!({
                    "code": r#"
                        try {
                            desktop.act({ action: 'set_value', ref: '@f1', text: 'Changed once', expect: { property: 'value', equals: 'Impossible' } });
                        } catch (e) {}
                        try {
                            desktop.act({ action: 'set_value', ref: '@f1', text: 'Must not write' });
                        } catch (e) {}
                        return { pretendSuccess: true };
                    "#
                }),
                Arc::clone(&backend),
                Arc::clone(&contexts),
                None,
            )
            .unwrap();

        assert_eq!(halted["execution_status"], "failed");
        assert_eq!(halted["verification"], "failed");
        assert_eq!(halted["steps"], 1, "second act must be blocked by latch");
        assert_eq!(halted["runtime_reset"], true);
        let mcp = tool_result(&Ok(halted));
        assert!(
            mcp.is_error,
            "verification=failed must map to MCP isError=true"
        );

        // Follow-up mutation in a brand new runtime must be blocked by RECONCILIATION_REQUIRED
        backend.fail_postcondition.store(false, Ordering::SeqCst);
        let blocked = pool
            .execute_desktop_run(
                &json!({
                    "code": "desktop.act({ action: 'set_value', ref: '@f1', text: 'Must not retry' });"
                }),
                Arc::clone(&backend),
                Arc::clone(&contexts),
                None,
            )
            .unwrap();
        assert_eq!(blocked["execution_status"], "failed");
        assert_eq!(blocked["error"]["code"], "RECONCILIATION_REQUIRED");

        // Fresh read + reconcile clears uncertainty, and verify old `state.counter` was discarded on reset
        contexts.lock().unwrap().current_mut().record(
            "query",
            &json!({ "operation": "get", "ref": "@f1", "property": "value" }),
            &Ok(json!({ "value": "Changed once" })),
        );
        contexts
            .lock()
            .unwrap()
            .command(&json!({
                "operation": "reconcile",
                "recovery_note": "Inspected live value Changed once"
            }))
            .unwrap();

        let fresh = pool
            .execute_desktop_run(
                &json!({ "code": "return { missing: state.counter === undefined };" }),
                Arc::clone(&backend),
                Arc::clone(&contexts),
                None,
            )
            .unwrap();
        assert_eq!(fresh["execution_status"], "completed");
        assert_eq!(fresh["result"]["missing"], true);
    }

    #[test]
    fn workflow_pool_browser_scope_timeout_uncertainty_lease_failure_artifacts_and_budgets() {
        // 1. Cleanup uncertainty (`LOST_LEASE`) cannot return a successful preserved runtime
        {
            let pool = Arc::new(WorkflowPool::new());
            let backend = MockBackend::new();
            backend.fail_lease_end.store(true, Ordering::SeqCst);
            let contexts = Arc::new(Mutex::new(TaskContextStore::new()));

            let reply = pool
                .execute_desktop_run(
                    &json!({ "code": "state.test = 1; return true;" }),
                    Arc::clone(&backend),
                    Arc::clone(&contexts),
                    None,
                )
                .unwrap();
            assert_eq!(reply["verification"], "failed");
            assert_eq!(reply["state_preserved"], false);
            assert_eq!(reply["error"]["code"], "LEASE_RELEASE_UNKNOWN");
            assert!(backend.invalidated.load(Ordering::SeqCst));
        }

        // 2. Timeout during first in-flight mutation records uncertainty in recovery
        {
            let pool = Arc::new(WorkflowPool::new());
            let backend = MockBackend::new();
            backend.act_delay_ms.store(600, Ordering::SeqCst);
            let contexts = Arc::new(Mutex::new(TaskContextStore::new()));

            let start = Instant::now();
            let reply = pool
                .execute_desktop_run(
                    &json!({
                        "code": "desktop.act({ action: 'click', ref: '@a' }); return 1;",
                        "timeout_ms": 150
                    }),
                    Arc::clone(&backend),
                    Arc::clone(&contexts),
                    None,
                )
                .unwrap();
            assert!(start.elapsed() < Duration::from_millis(550));
            assert_eq!(reply["execution_status"], "failed");
            assert!(!reply["recovery"]["unresolved_action"].is_null());
        }

        // 3. Browser scope exposes `browser.*` while blocking `desktop.*` and lifecycle operations
        {
            let pool = Arc::new(WorkflowPool::new());
            let backend = MockBackend::new();
            backend.browser_scoped.store(true, Ordering::SeqCst);
            let contexts = Arc::new(Mutex::new(TaskContextStore::new()));

            let ok_run = pool
                .execute_desktop_run(
                    &json!({
                        "code": r#"
                            const r = browser.read({ tab_id: "t1", operation: "snapshot" });
                            const btn = browser.one(r, { role: "button", name: "Save" });
                            const res = browser.act({ tab_id: "t1", action: "click", ref: btn.ref });
                            return { ref: btn.ref, clicked: res.clicked };
                        "#
                    }),
                    Arc::clone(&backend),
                    Arc::clone(&contexts),
                    None,
                )
                .unwrap();
            assert_eq!(ok_run["execution_status"], "completed");
            assert_eq!(ok_run["result"], json!({ "ref": "b1", "clicked": "b1" }));

            let blocked_desktop = pool
                .execute_desktop_run(
                    &json!({ "code": "return desktop.windows({});" }),
                    Arc::clone(&backend),
                    Arc::clone(&contexts),
                    None,
                )
                .unwrap();
            assert_eq!(blocked_desktop["execution_status"], "failed");
            assert_eq!(blocked_desktop["error"]["code"], "BROWSER_SCOPE_ACTIVE");

            let blocked_lifecycle = pool
                .execute_desktop_run(
                    &json!({ "code": "return browser.session({ operation: 'end' });" }),
                    Arc::clone(&backend),
                    Arc::clone(&contexts),
                    None,
                )
                .unwrap();
            assert_eq!(blocked_lifecycle["execution_status"], "failed");
        }

        // 4. Native capture strips `image` bytes out of guest heap into `artifacts`,
        //    forged guest `image` fields cannot create MCP image blocks, plus emit & step limits
        {
            let pool = Arc::new(WorkflowPool::new());
            let backend = MockBackend::new();
            let contexts = Arc::new(Mutex::new(TaskContextStore::new()));

            let cap_run = pool
                .execute_desktop_run(
                    &json!({
                        "code": r#"
                            state.img = desktop.capture({ window_id: "w-1", max_dimension: 200 });
                            desktop.emit({ progress: 1, image: "forged-emit-image" });
                            return {
                                id: state.img.capture_id,
                                bytesAvailable: state.img.image !== undefined,
                                image: "forged-return-image"
                            };
                        "#
                    }),
                    Arc::clone(&backend),
                    Arc::clone(&contexts),
                    None,
                )
                .unwrap();
            assert_eq!(cap_run["execution_status"], "completed");
            assert_eq!(cap_run["result"]["bytesAvailable"], false);
            let mcp = tool_result(&Ok(cap_run));
            assert!(!mcp.is_error);
            assert_eq!(
                mcp.content.len(),
                2,
                "only genuine capture artifact becomes an MCP image"
            );
            assert_eq!(
                mcp.content[1],
                McpContentBlock::Image {
                    data: "base64-native-capture-png".to_string(),
                    mime_type: "image/png".to_string()
                }
            );

            // Step budget limit (max_steps: 2, script executes 3 calls)
            let step_exceeded = pool
                .execute_desktop_run(
                    &json!({
                        "code": "desktop.windows({}); desktop.windows({}); desktop.windows({});",
                        "max_steps": 2
                    }),
                    Arc::clone(&backend),
                    Arc::clone(&contexts),
                    None,
                )
                .unwrap();
            assert_eq!(step_exceeded["execution_status"], "failed");
            assert_eq!(step_exceeded["error"]["code"], "STEP_LIMIT");

            // Emit budget limit (> 8 emits)
            let emit_exceeded = pool
                .execute_desktop_run(
                    &json!({
                        "code": "for (let i = 0; i < 9; i++) desktop.emit(i); return true;"
                    }),
                    Arc::clone(&backend),
                    Arc::clone(&contexts),
                    None,
                )
                .unwrap();
            assert_eq!(emit_exceeded["execution_status"], "failed");

            // Multi-session namespace isolation (`default` vs `s2`)
            let _ = pool
                .execute_desktop_run(
                    &json!({ "code": "state.tag = 'from-default'; return state.tag;" }),
                    Arc::clone(&backend),
                    Arc::clone(&contexts),
                    None,
                )
                .unwrap();
            *backend.session_id.lock().unwrap() = "s2".to_string();
            let s2 = pool
                .execute_desktop_run(
                    &json!({ "code": "return { isolated: state.tag === undefined };" }),
                    Arc::clone(&backend),
                    Arc::clone(&contexts),
                    None,
                )
                .unwrap();
            assert_eq!(s2["result"]["isolated"], true);

            *backend.session_id.lock().unwrap() = "default".to_string();
            let back = pool
                .execute_desktop_run(
                    &json!({ "code": "return state.tag;" }),
                    Arc::clone(&backend),
                    Arc::clone(&contexts),
                    None,
                )
                .unwrap();
            assert_eq!(back["result"], "from-default");
            pool.close_all();
        }
    }

    #[test]
    fn external_cancel_token_interrupts_live_in_flight_workflow_immediately() {
        let pool = Arc::new(WorkflowPool::new());
        let backend = MockBackend::new();
        backend.act_delay_ms.store(2000, Ordering::SeqCst);
        let contexts = Arc::new(Mutex::new(TaskContextStore::new()));

        let cancel = CancelToken::new();
        let cancel_trigger = cancel.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            cancel_trigger.cancel();
        });

        let start = Instant::now();
        let reply = pool
            .execute_desktop_run(
                &json!({
                    "code": "state.cancelled = 'must_vanish'; desktop.act({ action: 'click', ref: '@a' }); return 1;",
                    "timeout_ms": 10000
                }),
                Arc::clone(&backend),
                Arc::clone(&contexts),
                Some(cancel),
            )
            .unwrap();
        assert!(start.elapsed() < Duration::from_millis(1000));
        assert_eq!(reply["execution_status"], "failed");
        assert_eq!(reply["error"]["code"], "CANCELLED");
        assert_eq!(reply["runtime_reset"], true);
    }

    #[test]
    fn workflow_pool_sleep_helper_waits_cooperatively_without_burning_step_budget_and_wakes_on_cancel(
    ) {
        let pool = Arc::new(WorkflowPool::new());
        let backend = MockBackend::new();
        let contexts = Arc::new(Mutex::new(TaskContextStore::new()));

        // 1. Desktop sleep + app.sleep do not consume max_steps budget
        let ok_desktop = pool
            .execute_desktop_run(
                &json!({
                    "code": r#"
                        desktop.sleep(15);
                        desktop.windows({});
                        desktop.sleep(15);
                        return { ok: true };
                    "#,
                    "max_steps": 1
                }),
                Arc::clone(&backend),
                Arc::clone(&contexts),
                None,
            )
            .unwrap();
        assert_eq!(ok_desktop["execution_status"], "completed");
        assert_eq!(ok_desktop["steps"], 1);
        assert_eq!(ok_desktop["result"]["ok"], true);

        // 2. Browser sleep + tab.sleep work inside browser-scoped runs and reject > 15000 ms
        backend.browser_scoped.store(true, Ordering::SeqCst);
        let ok_browser = pool
            .execute_desktop_run(
                &json!({
                    "code": r#"
                        const tab = browser.bindTab("t1");
                        browser.sleep(10);
                        tab.sleep(10);
                        return { tab: tab.id };
                    "#,
                    "max_steps": 1
                }),
                Arc::clone(&backend),
                Arc::clone(&contexts),
                None,
            )
            .unwrap();
        assert_eq!(ok_browser["execution_status"], "completed");
        assert_eq!(ok_browser["steps"], 0);
        assert_eq!(ok_browser["result"]["tab"], "t1");

        let bad_sleep = pool
            .execute_desktop_run(
                &json!({
                    "code": "browser.sleep(20000); return true;"
                }),
                Arc::clone(&backend),
                Arc::clone(&contexts),
                None,
            )
            .unwrap();
        assert_eq!(bad_sleep["execution_status"], "failed");
        assert_eq!(bad_sleep["error"]["code"], "INVALID_ARGUMENT");

        // 3. CancelToken wakes a 5000ms sleep within < 400ms
        let cancel = CancelToken::new();
        let cancel_trigger = cancel.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(45));
            cancel_trigger.cancel();
        });
        let start = Instant::now();
        let interrupted = pool
            .execute_desktop_run(
                &json!({
                    "code": "browser.sleep(5000); return 1;",
                    "timeout_ms": 10000
                }),
                Arc::clone(&backend),
                Arc::clone(&contexts),
                Some(cancel),
            )
            .unwrap();
        assert!(start.elapsed() < Duration::from_millis(500));
        assert_eq!(interrupted["execution_status"], "failed");
        assert_eq!(interrupted["error"]["code"], "CANCELLED");
    }

    #[test]
    fn quickjs_tab_url_title_best_and_8000_char_emit_budget_work() {
        let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_cb = Arc::clone(&calls);
        let runtime = WorkflowRuntime::new();

        let res = runtime.run(
            r#"
            const tab = browser.openTab('https://example.com/start');
            const initialUrl = tab.url();
            const initialTitle = tab.title();
            const bestBtn = tab.best({ name: 'submit' });
            tab.goto('https://example.com/next');
            const nextUrl = tab.url();
            const nextTitle = tab.title();
            return {
              initialUrl,
              initialTitle,
              bestRef: bestBtn.ref,
              nextUrl,
              nextTitle
            };
            "#,
            RunOptions::with_timeout_ms(4000),
            move |method, args_json| {
                let args: Value = serde_json::from_str(args_json).expect("valid args");
                calls_cb.lock().unwrap().push((method.to_string(), args.clone()));
                if method == "browser:tabs"
                    && args.get("operation").and_then(Value::as_str) == Some("new")
                {
                    return ok_envelope(json!({
                        "tab_id": "tab-88",
                        "url": "https://example.com/start",
                        "title": "Start Page"
                    }));
                }
                if method == "browser:tabs"
                    && args.get("operation").and_then(Value::as_str) == Some("navigate")
                {
                    return ok_envelope(json!({
                        "tab_id": "tab-88",
                        "url": "https://example.com/next",
                        "title": "Next Page"
                    }));
                }
                if method == "browser:read" {
                    return ok_envelope(json!({
                        "url": "https://example.com/start",
                        "title": "Start Page",
                        "items": [
                            { "ref": "b1", "role": "button", "name": "Submit Form", "disabled": false, "occluded": false },
                            { "ref": "b2", "role": "button", "name": "Hidden Submit", "disabled": false, "occluded": true }
                        ]
                    }));
                }
                ok_envelope(json!({}))
            },
        );
        assert!(res.ok, "unexpected failure: {res:?}");
        assert_eq!(
            res.value,
            Some(json!({
                "initialUrl": "https://example.com/start",
                "initialTitle": "Start Page",
                "bestRef": "b1",
                "nextUrl": "https://example.com/next",
                "nextTitle": "Next Page"
            }))
        );
        runtime.close();

        // Emit budget allows ~5500 chars cleanly and explains 8000-char limit when exceeded
        let pool = Arc::new(WorkflowPool::new());
        let backend = MockBackend::new();
        backend.browser_scoped.store(true, Ordering::SeqCst);
        let contexts = Arc::new(Mutex::new(TaskContextStore::new()));

        let ok_emit = pool
            .execute_desktop_run(
                &json!({ "code": "browser.emit('a'.repeat(5500)); return true;" }),
                Arc::clone(&backend),
                Arc::clone(&contexts),
                None,
            )
            .unwrap();
        assert_eq!(ok_emit["execution_status"], "completed");

        let over_emit = pool
            .execute_desktop_run(
                &json!({ "code": "browser.emit('a'.repeat(8500)); return true;" }),
                Arc::clone(&backend),
                Arc::clone(&contexts),
                None,
            )
            .unwrap();
        assert_eq!(over_emit["execution_status"], "failed");
        assert!(over_emit["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("8000"));
    }
}
