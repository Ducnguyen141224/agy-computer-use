use agy_protocol::{tool_result, AgyError, AgyResult, TaskContextStore};
use agy_quickjs::{CancelToken, WorkflowBackend, WorkflowPool};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

struct ParityBackend {
    browser_scoped: AtomicBool,
    user_stopped: AtomicBool,
    fail_browser_wait: AtomicBool,
    browser_act_count: AtomicUsize,
}

impl ParityBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            browser_scoped: AtomicBool::new(false),
            user_stopped: AtomicBool::new(false),
            fail_browser_wait: AtomicBool::new(false),
            browser_act_count: AtomicUsize::new(0),
        })
    }
}

impl WorkflowBackend for ParityBackend {
    fn is_browser_scoped(&self) -> bool {
        self.browser_scoped.load(Ordering::SeqCst)
    }

    fn is_user_stopped(&self) -> bool {
        self.user_stopped.load(Ordering::SeqCst)
    }

    fn desktop_request(
        &self,
        method: &str,
        _params: &Value,
        _cancel: &CancelToken,
    ) -> AgyResult<Value> {
        match method {
            "session" => Ok(json!({ "session_id": "default" })),
            "lease" => Ok(json!({ "token": "lease-parity", "released": true })),
            "windows" => {
                // Simulate user pressing ESC right as a step completes
                if self.user_stopped.load(Ordering::SeqCst) {
                    return Err(AgyError::user_stopped("Escape pressed"));
                }
                Ok(json!({ "windows": [] }))
            }
            _ => Ok(json!({ "delivery": "sent", "verification": "passed" })),
        }
    }

    fn browser_request(
        &self,
        tool_name: &str,
        _params: &Value,
        _cancel: &CancelToken,
    ) -> AgyResult<Value> {
        match tool_name {
            "browser_wait" if self.fail_browser_wait.load(Ordering::SeqCst) => Ok(json!({
                "tab_id": "tab-1",
                "verification": "failed",
                "condition": "text",
                "reason": "Postcondition was not observed before timeout."
            })),
            "browser_act" => {
                self.browser_act_count.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "tab_id": "tab-1", "delivery": "sent", "verification": "not_requested" }))
            }
            _ => Ok(json!({ "tab_id": "tab-1", "verification": "passed" })),
        }
    }
}

#[test]
fn browser_caught_failed_wait_latches_halt_and_maps_to_mcp_is_error() {
    let pool = Arc::new(WorkflowPool::new());
    let backend = ParityBackend::new();
    backend.browser_scoped.store(true, Ordering::SeqCst);
    let contexts = Arc::new(Mutex::new(TaskContextStore::new()));

    // Seed browser runtime state
    let seed = pool
        .execute_desktop_run(
            &json!({ "code": "state.browserSeed = 99; return state.browserSeed;" }),
            Arc::clone(&backend),
            Arc::clone(&contexts),
            None,
        )
        .unwrap();
    assert_eq!(seed["result"], 99);

    // Browser wait fails with verification="failed", guest script catches it and tries browser.act!
    backend.fail_browser_wait.store(true, Ordering::SeqCst);
    let reply = pool
        .execute_desktop_run(
            &json!({
                "code": r#"
                    try {
                        browser.wait({ tab_id: 'tab-1', condition: 'text', ref: 'b1', equals: 'Never' });
                    } catch (e) {}
                    try {
                        browser.click('tab-1', 'b2');
                    } catch (e) {}
                    return { bypassed: true };
                "#
            }),
            Arc::clone(&backend),
            Arc::clone(&contexts),
            None,
        )
        .unwrap();

    assert_eq!(
        backend.browser_act_count.load(Ordering::SeqCst),
        0,
        "browser.click after caught failed browser.wait must NOT execute"
    );
    assert_eq!(reply["execution_status"], "failed");
    assert_eq!(reply["verification"], "failed");
    assert_eq!(reply["runtime_reset"], true);
    assert_eq!(reply["recovery"], json!({ "scoped_browser": true }));

    let mcp = tool_result(&Ok(reply));
    assert!(mcp.is_error, "MCP CallToolResult must set isError=true");

    // Subsequent browser workflow gets a clean reset state
    backend.fail_browser_wait.store(false, Ordering::SeqCst);
    let after = pool
        .execute_desktop_run(
            &json!({ "code": "return state.browserSeed === undefined;" }),
            Arc::clone(&backend),
            Arc::clone(&contexts),
            None,
        )
        .unwrap();
    assert_eq!(after["result"], true);
}

#[test]
fn oom_and_user_stopped_inside_pool_reset_cleanly_for_next_workflow() {
    let pool = Arc::new(WorkflowPool::new());
    let backend = ParityBackend::new();
    let contexts = Arc::new(Mutex::new(TaskContextStore::new()));

    // 1. Trigger 32 MiB OOM inside persistent state
    let oom = pool
        .execute_desktop_run(
            &json!({
                "code": "state.big = []; while (true) state.big.push(new Array(25000).fill('oom-test'));"
            }),
            Arc::clone(&backend),
            Arc::clone(&contexts),
            None,
        )
        .unwrap();
    assert_eq!(oom["execution_status"], "failed");
    assert_eq!(oom["verification"], "failed");
    assert_eq!(oom["runtime_reset"], true);
    assert!(tool_result(&Ok(oom)).is_error);

    // 2. Pool spawns a fresh healthy 32 MiB QuickJS runtime on next call
    let recovered = pool
        .execute_desktop_run(
            &json!({ "code": "state.fresh = 'healthy'; return state.fresh;" }),
            Arc::clone(&backend),
            Arc::clone(&contexts),
            None,
        )
        .unwrap();
    assert_eq!(recovered["execution_status"], "completed");
    assert_eq!(recovered["result"], "healthy");

    // 3. User stop latch overrides even a script that finishes without calling host APIs
    backend.user_stopped.store(true, Ordering::SeqCst);
    let stopped = pool
        .execute_desktop_run(
            &json!({ "code": "return { finished: true };" }),
            Arc::clone(&backend),
            Arc::clone(&contexts),
            None,
        )
        .unwrap();
    assert_eq!(stopped["execution_status"], "failed");
    assert_eq!(stopped["error"]["code"], "USER_STOPPED");
    assert_eq!(stopped["runtime_reset"], true);
}
