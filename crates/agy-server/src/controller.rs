use agy_browser::BrowserController;
use agy_protocol::{
    find_tool, get_guide, validate_call, validate_call_by_name, AgyError, AgyResult, HostBridge,
    TaskContextStore, VisionHooks,
};
use agy_quickjs::{is_desktop_mutating, CancelToken, WorkflowBackend, WorkflowPool};
use agy_win_core::WinCoreService;
use agy_win_vision::VisionEngine;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// Thread-safe lazy wrapper around `WinCoreService` implementing `HostBridge`.
/// Lazily starts the dedicated STA COM UIA3 thread on first native desktop/host call,
/// and cleanly increments `generation` if invalidated or restarted.
pub struct LazyHostBridge {
    vision: Arc<VisionEngine>,
    core: Mutex<Option<Arc<WinCoreService>>>,
    generation: AtomicU64,
    alive: AtomicBool,
}

impl LazyHostBridge {
    pub fn new(vision: Arc<VisionEngine>) -> Self {
        Self {
            vision,
            core: Mutex::new(None),
            generation: AtomicU64::new(1),
            alive: AtomicBool::new(true),
        }
    }

    pub fn ensure_service(&self) -> AgyResult<Arc<WinCoreService>> {
        let mut guard = self.core.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.as_ref() {
            return Ok(Arc::clone(existing));
        }
        let hooks: Arc<dyn VisionHooks> = self.vision.clone();
        let created = Arc::new(WinCoreService::new(hooks)?);
        self.alive.store(true, Ordering::SeqCst);
        *guard = Some(Arc::clone(&created));
        Ok(created)
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub fn invalidate(&self) {
        let mut guard = self.core.lock().unwrap_or_else(|e| e.into_inner());
        if guard.take().is_some() {
            self.alive.store(false, Ordering::SeqCst);
            self.generation.fetch_add(1, Ordering::SeqCst);
        }
    }

    pub fn shutdown(&self) {
        let mut guard = self.core.lock().unwrap_or_else(|e| e.into_inner());
        let _ = guard.take();
        self.alive.store(false, Ordering::SeqCst);
    }

    pub fn dispatch(&self, method: &str, params: &Value) -> AgyResult<Value> {
        let svc = self.ensure_service()?;
        let res = svc.dispatch(method, params);
        if let Err(ref err) = res {
            if err.code == "UI_THREAD_CLOSED" {
                self.invalidate();
            }
        }
        res
    }
}

impl HostBridge for LazyHostBridge {
    fn request(&self, method: &str, params: &Value) -> Result<Value, AgyError> {
        self.dispatch(method, params)
    }

    fn is_user_stopped(&self) -> bool {
        self.vision.is_user_stopped()
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }
}

struct ControllerWorkflowBackend {
    bridge: Arc<LazyHostBridge>,
    browser: Arc<BrowserController>,
    rt_handle: Handle,
}

impl ControllerWorkflowBackend {
    fn run_async_with_cancel<T: Send + 'static>(
        &self,
        cancel: &CancelToken,
        make_fut: impl FnOnce(CancellationToken) -> tokio::task::JoinHandle<T>,
    ) -> Option<T> {
        let tokio_cancel = CancellationToken::new();
        let watcher_tok = tokio_cancel.clone();
        let qjs_cancel = cancel.clone();
        let done = Arc::new(AtomicBool::new(false));
        let done_watch = Arc::clone(&done);

        self.rt_handle.spawn(async move {
            while !done_watch.load(Ordering::Acquire) {
                if qjs_cancel.is_cancelled() {
                    watcher_tok.cancel();
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });

        let (tx, rx) = mpsc::sync_channel::<T>(1);
        let join = make_fut(tokio_cancel);
        self.rt_handle.spawn(async move {
            if let Ok(val) = join.await {
                let _ = tx.send(val);
            }
            done.store(true, Ordering::Release);
        });

        rx.recv().ok()
    }
}

impl WorkflowBackend for ControllerWorkflowBackend {
    fn is_browser_scoped(&self) -> bool {
        self.browser.scoped()
    }

    fn is_user_stopped(&self) -> bool {
        self.bridge.is_user_stopped()
    }

    fn generation(&self) -> u64 {
        self.bridge.generation()
    }

    fn is_native_alive(&self) -> bool {
        self.bridge.is_alive()
    }

    fn invalidate_native(&self) {
        self.bridge.invalidate();
    }

    fn desktop_request(
        &self,
        method: &str,
        params: &Value,
        _cancel: &CancelToken,
    ) -> AgyResult<Value> {
        self.bridge.dispatch(method, params)
    }

    fn browser_request(
        &self,
        tool_name: &str,
        params: &Value,
        cancel: &CancelToken,
    ) -> AgyResult<Value> {
        let browser = Arc::clone(&self.browser);
        let name = tool_name.to_string();
        let args = params.clone();
        let handle = self.rt_handle.clone();

        self.run_async_with_cancel(cancel, move |tok| {
            handle.spawn(async move { browser.request_result(&name, &args, Some(tok)).await })
        })
        .unwrap_or_else(|| Err(AgyError::new("CANCELLED", "Workflow was cancelled.")))
    }

    fn begin_browser_workflow_activity(&self, cancel: &CancelToken) -> AgyResult<()> {
        let browser = Arc::clone(&self.browser);
        let handle = self.rt_handle.clone();
        let _ = self.run_async_with_cancel(cancel, move |tok| {
            handle.spawn(async move {
                browser.begin_workflow_activity(Some(tok)).await;
            })
        });
        Ok(())
    }

    fn end_browser_workflow_activity(&self) {
        let browser = Arc::clone(&self.browser);
        let (tx, rx) = mpsc::sync_channel::<()>(1);
        self.rt_handle.spawn(async move {
            browser.end_workflow_activity().await;
            let _ = tx.send(());
        });
        let _ = rx.recv_timeout(Duration::from_millis(1500));
    }
}

/// Top-level orchestrator
pub struct DesktopController {
    vision: Arc<VisionEngine>,
    bridge: Arc<LazyHostBridge>,
    browser: Arc<BrowserController>,
    contexts: Arc<Mutex<TaskContextStore>>,
    workflows: Arc<WorkflowPool>,
    last_generation: AtomicU64,
    queue_lock: tokio::sync::Mutex<()>,
    closed: AtomicBool,
    rt_handle: Handle,
}

impl DesktopController {
    pub fn new(rt_handle: Handle) -> Arc<Self> {
        let vision = Arc::new(VisionEngine::new());
        let bridge = Arc::new(LazyHostBridge::new(Arc::clone(&vision)));
        let host_bridge: Arc<dyn HostBridge> = bridge.clone();
        let browser = Arc::new(BrowserController::new(host_bridge));
        let contexts = Arc::new(Mutex::new(TaskContextStore::new()));
        let workflows = Arc::new(WorkflowPool::new());

        // Wire hardware ESC / physical mouse takeover listener matching `bridge.on('controlStop', ...)`
        {
            let wf = Arc::clone(&workflows);
            let ctxs = Arc::clone(&contexts);
            let br = Arc::clone(&browser);
            let handle = rt_handle.clone();
            vision.on_control_stopped(move |_reason| {
                wf.stop_active_run();
                wf.close_all();
                ctxs.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .invalidate_all();
                let br_stop = Arc::clone(&br);
                handle.spawn(async move {
                    br_stop.stop("USER_STOPPED").await;
                });
            });
        }

        Arc::new(Self {
            vision,
            bridge,
            browser,
            contexts,
            workflows,
            last_generation: AtomicU64::new(0),
            queue_lock: tokio::sync::Mutex::new(()),
            closed: AtomicBool::new(false),
            rt_handle,
        })
    }

    pub fn vision(&self) -> &Arc<VisionEngine> {
        &self.vision
    }

    pub fn browser(&self) -> &Arc<BrowserController> {
        &self.browser
    }

    fn sync_epoch(&self) {
        let current = self.bridge.generation();
        let prev = self.last_generation.swap(current, Ordering::SeqCst);
        if prev != 0 && prev != current {
            self.workflows.close_all();
            self.contexts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .on_helper_generation_reset();
        }
    }

    async fn call_native(&self, method: &str, args: &Value) -> AgyResult<Value> {
        let bridge = Arc::clone(&self.bridge);
        let m = method.to_string();
        let a = args.clone();

        let reply = tokio::task::spawn_blocking(move || bridge.dispatch(&m, &a))
            .await
            .map_err(|e| {
                AgyError::new("NATIVE_ERROR", format!("Native worker join failed: {e}"))
            })?;

        match &reply {
            Ok(data) => {
                self.sync_epoch();
                let mut store = self.contexts.lock().unwrap_or_else(|e| e.into_inner());
                if method != "lease" && method != "session" {
                    store.current_mut().record(method, args, &reply);
                }
                let verif_failed =
                    data.get("verification").and_then(Value::as_str) == Some("failed");
                let delivery = data.get("delivery").and_then(Value::as_str);
                if is_desktop_mutating(method, args)
                    && verif_failed
                    && matches!(delivery, Some("sent" | "unknown"))
                {
                    store
                        .current_mut()
                        .uncertain(method, args, "VERIFICATION_FAILED", delivery);
                }
            }
            Err(err) => {
                let mut store = self.contexts.lock().unwrap_or_else(|e| e.into_inner());
                if !self.bridge.is_alive() {
                    self.workflows.close_all();
                    store.invalidate_all();
                    if is_desktop_mutating(method, args) {
                        store.current_mut().uncertain(method, args, &err.code, None);
                    }
                } else {
                    if method != "lease" && method != "session" {
                        store.current_mut().record(method, args, &reply);
                    }
                    if is_desktop_mutating(method, args) && err.delivery() == Some("unknown") {
                        store
                            .current_mut()
                            .uncertain(method, args, &err.code, Some("unknown"));
                    }
                }
            }
        }

        reply
    }

    fn handle_session_change(&self, args: &Value, data: &Value) {
        let op = args.get("operation").and_then(Value::as_str).unwrap_or("");
        let mut store = self.contexts.lock().unwrap_or_else(|e| e.into_inner());
        if op == "reset" {
            let active = store.active_session().to_string();
            self.workflows.close_session(&active);
            store.reset_active_session();
        } else if op == "end" {
            if let Some(ended) = data.get("ended").and_then(Value::as_str) {
                self.workflows.close_session(ended);
                let next = data.get("session_id").and_then(Value::as_str);
                store.end_session(ended, next);
                return;
            }
        }
        if let Some(next_id) = data.get("session_id").and_then(Value::as_str) {
            store.switch_session(next_id);
        }
    }

    pub async fn request(
        &self,
        name: &str,
        args: Value,
        cancel: Option<CancellationToken>,
    ) -> AgyResult<Value> {
        let op = args.get("operation").and_then(Value::as_str).unwrap_or("");

        // Fast-path interrupt when browser is waiting without blocking behind `queue_lock`
        if name == "desktop_system"
            && op == "control_stop"
            && self.browser.scoped()
            && !self.closed.load(Ordering::SeqCst)
        {
            validate_call_by_name(name, &args)?;
            let _ = self.vision.control_request("control_stop", &args);
            self.workflows.stop_active_run();
            let br = Arc::clone(&self.browser);
            tokio::spawn(async move {
                br.stop("USER_STOPPED").await;
            });
            return self.call_native("system", &args).await;
        }

        let _serial = self.queue_lock.lock().await;
        if self.closed.load(Ordering::SeqCst)
            || cancel.as_ref().is_some_and(CancellationToken::is_cancelled)
        {
            return Err(AgyError::new(
                "CANCELLED",
                "Request stopped before execution.",
            ));
        }

        let tool = find_tool(name)
            .ok_or_else(|| AgyError::new("UNKNOWN_TOOL", "Unknown desktop tool."))?;
        validate_call(tool, &args)?;

        // A latched stop is not a new keypress. Reject before starting Chrome,
        // allocating a workflow or attempting to reuse a stopped browser scope.
        if self.vision.is_user_stopped() {
            if name == "desktop_run" || (name == "browser_session" && op == "start") {
                return Err(AgyError::with_details(
                    "USER_STOPPED",
                    "Control remains paused from a previous stop. Only after a new explicit user request to continue, call desktop_system with operation control_resume directly.",
                    json!({"delivery":"not_sent","paused":true,"replayed_actions":0}),
                ));
            }
            if name == "desktop_system" && op == "control_resume" && self.browser.scoped() {
                // stop() disposes the connection but retains the scope. Retire
                // it before unpausing so browser_once can start a fresh session.
                self.browser.close(false).await?;
                self.workflows.close_browser_runtime();
            }
        }

        if name.starts_with("browser_") {
            let reply = self.browser.request_result(name, &args, cancel).await;
            if name == "browser_session" && op == "end" && reply.is_ok() {
                self.workflows.close_browser_runtime();
            }
            return reply;
        }

        if name == "desktop_help" {
            let topic = args.get("topic").and_then(Value::as_str).unwrap_or("core");
            let instructions = get_guide(topic)
                .ok_or_else(|| AgyError::invalid_argument("Unknown computer-use guide."))?;
            return Ok(json!({
                "topic": topic,
                "instructions": instructions
            }));
        }

        if name == "desktop_context" {
            return self
                .contexts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .command(&args);
        }

        if self.browser.scoped()
            && name != "desktop_run"
            && !(name == "desktop_system"
                && matches!(
                    op,
                    "status"
                        | "permissions"
                        | "version"
                        | "control_status"
                        | "control_stop"
                        | "control_resume"
                        | "control_end"
                ))
        {
            return Err(AgyError::new(
                "BROWSER_SCOPE_ACTIVE",
                "This task is scoped to owned browser tabs. Desktop reads/input are blocked. End browser_session explicitly before a desktop task.",
            ));
        }

        let once = name == "desktop_run" && args.get("browser_once").is_some();
        if once {
            // The serial queue protects ownership from start through cleanup.
            // Never take over a persistent session (including a user handoff).
            if self.browser.scoped() {
                return Err(AgyError::new(
                    "BROWSER_SESSION_EXISTS",
                    "Omit browser_once to use the active session.",
                ));
            }
            let start = match args["browser_once"].as_str() {
                Some("existing") => json!({"operation":"start","connection":"existing"}),
                Some("isolated_headless") => {
                    json!({"operation":"start","connection":"isolated","headless":true})
                }
                _ => return Err(AgyError::invalid_argument("Unsupported browser_once mode.")),
            };
            if let Err(err) = self
                .browser
                .request_result("browser_session", &start, cancel.clone())
                .await
            {
                let _ = self.browser.close(false).await;
                return Err(err);
            }
        }

        let needs_control_arm = (matches!(
            name,
            "desktop_windows"
                | "desktop_observe"
                | "desktop_find"
                | "desktop_capture"
                | "desktop_query"
                | "desktop_read"
                | "desktop_act"
                | "desktop_batch"
        ) || (name == "desktop_run" && !once && !self.browser.scoped())
            || (name == "desktop_system" && is_desktop_mutating("system", &args)))
            && !self.vision.is_user_stopped();

        if needs_control_arm {
            let scope = self
                .call_native("system", &json!({ "operation": "control_start" }))
                .await;
            let recovery_read = matches!(
                name,
                "desktop_windows"
                    | "desktop_observe"
                    | "desktop_find"
                    | "desktop_capture"
                    | "desktop_query"
            ) || (name == "desktop_read" && matches!(op, "snapshot" | "ocr"));
            if let Err(err) = scope {
                if !(err.code == "USER_STOPPED" && recovery_read) {
                    return Err(err);
                }
            }
        }

        if name == "desktop_run" {
            let backend = Arc::new(ControllerWorkflowBackend {
                bridge: Arc::clone(&self.bridge),
                browser: Arc::clone(&self.browser),
                rt_handle: self.rt_handle.clone(),
            });
            let pool = Arc::clone(&self.workflows);
            let ctxs = Arc::clone(&self.contexts);
            let qjs_cancel = CancelToken::new();
            let done_notify = Arc::new(Notify::new());

            if let Some(tc) = cancel {
                let qjs_watch = qjs_cancel.clone();
                let done_watch = Arc::clone(&done_notify);
                tokio::spawn(async move {
                    tokio::select! {
                        _ = tc.cancelled() => {
                            qjs_watch.cancel();
                        }
                        _ = done_watch.notified() => {}
                    }
                });
            }

            let res = tokio::task::spawn_blocking(move || {
                pool.execute_desktop_run(&args, backend, ctxs, Some(qjs_cancel))
            })
            .await
            .map_err(|e| {
                AgyError::new("NATIVE_ERROR", format!("Workflow task join failed: {e}"))
            }).and_then(|run| run);

            done_notify.notify_one();
            if once {
                let closed = self.browser.close(false).await;
                self.workflows.close_browser_runtime();
                // Preserve the original workflow error, especially unknown delivery.
                if res.is_ok() {
                    closed?;
                }
            }
            return res;
        }

        let was_browser_scoped =
            name == "desktop_system" && op == "control_end" && self.browser.scoped();
        if was_browser_scoped {
            self.browser.close(false).await?;
            self.workflows.close_browser_runtime();
        }

        let method = &name[8..];
        let is_version_op = method == "system" && op == "version";
        let is_status_op = method == "system" && (op == "version" || op == "status");
        let native_args = if method == "batch" {
            let mut cloned = args.clone();
            if let Some(obj) = cloned.as_object_mut() {
                if let Some(cmds) = obj.get("commands").and_then(Value::as_array) {
                    let mapped: Vec<Value> = cmds
                        .iter()
                        .map(|item| {
                            let sub_tool = item
                                .get("tool")
                                .and_then(Value::as_str)
                                .unwrap_or("desktop_system");
                            let sub_method = sub_tool.strip_prefix("desktop_").unwrap_or(sub_tool);
                            let sub_params = item.get("arguments").cloned().unwrap_or(json!({}));
                            json!({
                                "method": sub_method,
                                "params": sub_params
                            })
                        })
                        .collect();
                    obj.insert("commands".to_string(), Value::Array(mapped));
                }
            }
            cloned
        } else {
            args
        };

        let mut reply = match self.call_native(method, &native_args).await {
            Ok(val) => val,
            Err(err) if was_browser_scoped && err.code == "DESKTOP_UNAVAILABLE" => {
                json!({ "control_active": false, "ended": true })
            }
            Err(err) => return Err(err),
        };
        if is_status_op {
            let cached = if is_version_op
                && std::env::var_os("AGY_DESKTOP_TEST_SCOPE").is_none()
                && crate::updater::read_cached_update_info().is_none()
            {
                tokio::task::spawn_blocking(|| crate::updater::check_latest_release(None, 3500))
                    .await
                    .ok()
                    .and_then(Result::ok)
            } else {
                crate::updater::read_cached_update_info()
            };
            if let (Some(obj), Some(upd)) = (reply.as_object_mut(), cached) {
                obj.insert("update".to_string(), upd.to_status_json());
            }
        }
        if method == "session" {
            self.handle_session_change(&native_args, &reply);
        }
        Ok(reply)
    }

    pub async fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.workflows.close_all();
        let _ = self.browser.close(true).await;
        self.bridge.shutdown();
        self.vision.shutdown();
    }
}
