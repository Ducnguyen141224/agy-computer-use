use crate::runtime::{utf16_len, CancelToken, RunOptions, WorkflowRuntime, DEFAULT_TIMEOUT_MS};
use agy_protocol::{
    err_envelope, ok_envelope, validate_call_by_name, AgyError, AgyResult, HostBridge,
    TaskContextStore,
};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const BROWSER_RUNTIME_KEY: &str = "__browser__";
pub const DEFAULT_MAX_STEPS: usize = 30;
pub const MAX_STEPS_LIMIT: usize = 120;
pub const MAX_STEP_ARGS_CHARS: usize = 120_000;
pub const MAX_EMIT_COUNT: usize = 8;
pub const MAX_EMIT_CHARS: usize = 8_000;
pub const MAX_WORKFLOW_ARTIFACTS: usize = 2;

const DESKTOP_READ_OPERATIONS: &[&str] = &[
    "status",
    "permissions",
    "version",
    "list_apps",
    "list_displays",
    "window_info",
    "clipboard_get",
    "list_surfaces",
    "list_notifications",
    "cursor_status",
    "control_status",
    "control_stop",
    "control_resume",
    "control_start",
    "control_end",
];

const ALLOWED_DESKTOP_METHODS: &[&str] = &[
    "windows", "observe", "find", "act", "query", "system", "capture", "read",
];

const ALLOWED_BROWSER_METHODS: &[&str] = &[
    "session", "tabs", "read", "act", "wait", "capture", "dialog",
];

/// Native protocol helper.
pub fn is_desktop_mutating(method: &str, args: &Value) -> bool {
    if args.get("open").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    match method {
        "act" | "batch" => true,
        "read" => args.get("operation").and_then(Value::as_str) == Some("collect"),
        "system" => {
            let op = args
                .get("operation")
                .and_then(Value::as_str)
                .unwrap_or_default();
            !DESKTOP_READ_OPERATIONS.contains(&op)
        }
        _ => false,
    }
}

/// Native protocol helper.
pub fn is_browser_mutating(sub: &str, args: &Value) -> bool {
    match sub {
        "act" => true,
        "tabs" => matches!(
            args.get("operation").and_then(Value::as_str),
            Some(
                "new"
                    | "navigate"
                    | "back"
                    | "forward"
                    | "reload"
                    | "activate"
                    | "close"
                    | "claim_tab"
            )
        ),
        "dialog" => matches!(
            args.get("operation").and_then(Value::as_str),
            Some("accept" | "dismiss")
        ),
        _ => false,
    }
}

/// Host abstraction consumed by [`WorkflowPool`] to execute `desktop_run` workflows
/// across both desktop (`desktop_*`) and browser-scoped (`browser_*`) modes.
pub trait WorkflowBackend: Send + Sync {
    fn is_browser_scoped(&self) -> bool {
        false
    }

    fn is_user_stopped(&self) -> bool {
        false
    }

    fn generation(&self) -> u64 {
        1
    }

    fn is_native_alive(&self) -> bool {
        true
    }

    fn invalidate_native(&self) {}

    fn desktop_request(
        &self,
        method: &str,
        params: &Value,
        cancel: &CancelToken,
    ) -> AgyResult<Value>;

    fn browser_request(
        &self,
        tool_name: &str,
        params: &Value,
        cancel: &CancelToken,
    ) -> AgyResult<Value> {
        let _ = (tool_name, params, cancel);
        Err(AgyError::new(
            "BROWSER_NOT_ACTIVE",
            "Start a browser_session before calling browser.* inside workflows.",
        ))
    }

    fn begin_browser_workflow_activity(&self, _cancel: &CancelToken) -> AgyResult<()> {
        Ok(())
    }

    fn end_browser_workflow_activity(&self) {}
}

/// Ready-to-use adapter wrapping any [`agy_protocol::HostBridge`] as a desktop [`WorkflowBackend`].
pub struct HostBridgeBackend<B> {
    bridge: Arc<B>,
}

impl<B: HostBridge> HostBridgeBackend<B> {
    pub fn new(bridge: Arc<B>) -> Self {
        Self { bridge }
    }
}

impl<B: HostBridge> WorkflowBackend for HostBridgeBackend<B> {
    fn is_user_stopped(&self) -> bool {
        self.bridge.is_user_stopped()
    }

    fn generation(&self) -> u64 {
        self.bridge.generation()
    }

    fn desktop_request(
        &self,
        method: &str,
        params: &Value,
        _cancel: &CancelToken,
    ) -> AgyResult<Value> {
        self.bridge.request(method, params)
    }
}

struct ExecTrackers {
    latch: Option<AgyError>,
    steps: usize,
    characters: usize,
    browser_ms: u128,
    emitted: Vec<Value>,
    artifacts: Vec<Value>,
}

/// Multi-session `WorkflowRuntime` manager & `desktop_run` orchestrator porting
/// `DesktopController.#run`, `#session`, `#epoch`, and `controlStop` lifecycle 1-to-1.
pub struct WorkflowPool {
    runtimes: Mutex<HashMap<String, Arc<WorkflowRuntime>>>,
    last_generation: Mutex<u64>,
    active_stop: Mutex<Option<CancelToken>>,
}

impl Default for WorkflowPool {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for WorkflowPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self
            .runtimes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        f.debug_struct("WorkflowPool")
            .field("active_runtimes", &count)
            .finish()
    }
}

impl WorkflowPool {
    pub fn new() -> Self {
        Self {
            runtimes: Mutex::new(HashMap::new()),
            last_generation: Mutex::new(0),
            active_stop: Mutex::new(None),
        }
    }

    /// Returns the number of live session/browser QuickJS runtimes currently cached in RAM.
    pub fn len(&self) -> usize {
        self.runtimes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Cancels any currently executing `desktop_run` workflow (invoked on `control_stop` / Escape).
    pub fn stop_active_run(&self) {
        let token = self
            .active_stop
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(t) = token {
            t.cancel();
        }
    }

    /// Closes and removes a single desktop session's QuickJS runtime (e.g. on `desktop_session reset`/`end`).
    pub fn close_session(&self, session_id: &str) {
        let removed = self
            .runtimes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        if let Some(rt) = removed {
            rt.close();
        }
    }

    /// Closes and removes the browser-scoped QuickJS runtime (`"__browser__"` on `browser_session end`).
    pub fn close_browser_runtime(&self) {
        self.close_session(BROWSER_RUNTIME_KEY);
    }

    /// Closes and discards every cached QuickJS runtime across all sessions.
    pub fn close_all(&self) {
        self.stop_active_run();
        let drained: Vec<Arc<WorkflowRuntime>> = {
            let mut guard = self.runtimes.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain().map(|(_, rt)| rt).collect()
        };
        for rt in drained {
            rt.close();
        }
    }

    fn sync_epoch(&self, current_gen: u64, contexts: &Mutex<TaskContextStore>) {
        let mut gen_guard = self
            .last_generation
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *gen_guard != 0 && *gen_guard != current_gen {
            drop(gen_guard);
            self.close_all();
            contexts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .on_helper_generation_reset();
            let mut gen_guard2 = self
                .last_generation
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *gen_guard2 = current_gen;
            return;
        }
        *gen_guard = current_gen;
    }

    fn get_or_create_runtime(&self, key: &str) -> Arc<WorkflowRuntime> {
        let mut guard = self.runtimes.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(key) {
            if !existing.is_closed() {
                return Arc::clone(existing);
            }
        }
        let created = Arc::new(WorkflowRuntime::new());
        guard.insert(key.to_string(), Arc::clone(&created));
        created
    }

    fn discard_runtime(&self, key: &str, runtime: &Arc<WorkflowRuntime>) {
        runtime.close();
        let mut guard = self.runtimes.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(current) = guard.get(key) {
            if Arc::ptr_eq(current, runtime) {
                guard.remove(key);
            }
        }
    }

    fn call_native(
        &self,
        backend: &dyn WorkflowBackend,
        contexts: &Mutex<TaskContextStore>,
        method: &str,
        params: &Value,
        cancel: &CancelToken,
    ) -> AgyResult<Value> {
        let reply = backend.desktop_request(method, params, cancel);
        if reply.is_err() && !backend.is_native_alive() {
            self.close_all();
            let mut store = contexts.lock().unwrap_or_else(|e| e.into_inner());
            store.invalidate_all();
            if is_desktop_mutating(method, params) {
                let code = reply
                    .as_ref()
                    .err()
                    .map(|e| e.code.as_str())
                    .unwrap_or("NATIVE_ERROR");
                store.current_mut().uncertain(method, params, code, None);
            }
            return reply;
        }

        self.sync_epoch(backend.generation(), contexts);

        if method != "lease" && method != "session" {
            let mut store = contexts.lock().unwrap_or_else(|e| e.into_inner());
            store.current_mut().record(method, params, &reply);
            if is_desktop_mutating(method, params) {
                match &reply {
                    Ok(data) => {
                        let verif_failed =
                            data.get("verification").and_then(Value::as_str) == Some("failed");
                        let delivery = data.get("delivery").and_then(Value::as_str);
                        if verif_failed && matches!(delivery, Some("sent" | "unknown")) {
                            store.current_mut().uncertain(
                                method,
                                params,
                                "VERIFICATION_FAILED",
                                delivery,
                            );
                        }
                    }
                    Err(err) => {
                        if err.delivery() == Some("unknown") {
                            store.current_mut().uncertain(
                                method,
                                params,
                                &err.code,
                                Some("unknown"),
                            );
                        }
                    }
                }
            }
        }

        reply
    }

    /// Executes a `desktop_run` MCP tool call with 100% behavioral parity to `DesktopController.#run`:
    /// - Validates `desktop_run` schema (`code`, `max_steps` 1..=120 default 30, `timeout_ms` 100..=90000 default 25000).
    /// - Synchronizes session ID & native input lease in desktop mode, or uses `"__browser__"` namespace in browser scope.
    /// - Enforces step limit, emit budget (<= 8 emits, <= 8000 JSON chars each), image budget (<= 2 captures, stripping
    ///   `image` bytes into `artifacts` + `image_index`), scope isolation, lifecycle call blocking, and failed-postcondition
    ///   `WORKFLOW_HALTED` latching even when guest JS wraps calls in `try/catch`.
    /// - Preserves `state` across successful runs and resets the runtime cleanly on any failure, timeout, cancellation, or lost lease.
    pub fn execute_desktop_run<B>(
        self: &Arc<Self>,
        args: &Value,
        backend: Arc<B>,
        contexts: Arc<Mutex<TaskContextStore>>,
        external_cancel: Option<CancelToken>,
    ) -> AgyResult<Value>
    where
        B: WorkflowBackend + 'static,
    {
        if external_cancel
            .as_ref()
            .is_some_and(CancelToken::is_cancelled)
        {
            return Err(AgyError::new(
                "CANCELLED",
                "Request stopped before execution.",
            ));
        }

        validate_call_by_name("desktop_run", args)?;

        let code = args
            .get("code")
            .and_then(Value::as_str)
            .ok_or_else(|| AgyError::invalid_argument("arguments.code is required."))?;
        let max_steps = usize::try_from(
            args.get("max_steps")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_MAX_STEPS as u64),
        )
        .unwrap_or(DEFAULT_MAX_STEPS)
        .clamp(1, MAX_STEPS_LIMIT);
        let timeout_ms = args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_TIMEOUT_MS);

        let run_cancel = match &external_cancel {
            Some(parent) => parent.child(),
            None => CancelToken::new(),
        };

        let browser_mode = backend.is_browser_scoped();
        if args.get("browser_once").is_some() && !browser_mode {
            return Err(AgyError::new(
                "BROWSER_NOT_ACTIVE",
                "The temporary browser scope is unavailable.",
            ));
        }
        let session_id = if !browser_mode {
            let info = self.call_native(
                backend.as_ref(),
                &contexts,
                "session",
                &json!({ "operation": "info" }),
                &run_cancel,
            )?;
            let sid = info
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or("default")
                .to_string();
            contexts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .switch_session(sid.clone());
            sid
        } else {
            contexts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .active_session()
                .to_string()
        };

        let runtime_key = if browser_mode {
            BROWSER_RUNTIME_KEY.to_string()
        } else {
            session_id.clone()
        };

        let runtime = self.get_or_create_runtime(&runtime_key);
        let started = Instant::now();

        {
            let mut stop_guard = self.active_stop.lock().unwrap_or_else(|e| e.into_inner());
            *stop_guard = Some(run_cancel.clone());
        }

        let trackers = Arc::new(Mutex::new(ExecTrackers {
            latch: None,
            steps: 0,
            characters: 0,
            browser_ms: 0,
            emitted: Vec::new(),
            artifacts: Vec::new(),
        }));
        let mutation_sent = Arc::new(AtomicBool::new(false));
        let mutating_in_flight = Arc::new(AtomicBool::new(false));

        let mut lease_token: Option<String> = None;
        let mut lease_generation = backend.generation();

        let run_result: AgyResult<Value> = (|| {
            if !browser_mode {
                let locked = self.call_native(
                    backend.as_ref(),
                    &contexts,
                    "lease",
                    &json!({ "operation": "begin" }),
                    &run_cancel,
                )?;
                lease_token = locked
                    .get("token")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                lease_generation = backend.generation();
            }

            let disp_pool = Arc::clone(self);
            let disp_backend = Arc::clone(&backend);
            let disp_contexts = Arc::clone(&contexts);
            let disp_trackers = Arc::clone(&trackers);
            let disp_mut_sent = Arc::clone(&mutation_sent);
            let disp_mut_inflight = Arc::clone(&mutating_in_flight);
            let disp_cancel = run_cancel.clone();

            let outcome = runtime.run(
                code,
                RunOptions {
                    timeout_ms,
                    cancel: Some(run_cancel.clone()),
                },
                move |method, encoded| {
                    dispatch_workflow_step(
                        &disp_pool,
                        disp_backend.as_ref(),
                        &disp_contexts,
                        &disp_trackers,
                        &disp_mut_sent,
                        &disp_mut_inflight,
                        &disp_cancel,
                        browser_mode,
                        max_steps,
                        method,
                        encoded,
                    )
                },
            );

            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let mut tr = trackers.lock().unwrap_or_else(|e| e.into_inner());
            if backend.is_user_stopped() {
                tr.latch = Some(AgyError::user_stopped(
                    "Escape stopped the workflow. Resume only after a new explicit user instruction.",
                ));
            }

            if !outcome.ok || tr.latch.is_some() {
                run_cancel.cancel();
                self.discard_runtime(&runtime_key, &runtime);

                let final_err = tr
                    .latch
                    .clone()
                    .or_else(|| outcome.error.clone())
                    .unwrap_or_else(|| AgyError::new("SCRIPT_ERROR", "Workflow failed."));

                if mutating_in_flight.load(Ordering::SeqCst) && !browser_mode {
                    let mut store = contexts.lock().unwrap_or_else(|e| e.into_inner());
                    if store.current().uncertainty.is_none() {
                        store
                            .current_mut()
                            .uncertain("run", &json!({}), &final_err.code, None);
                    }
                }

                let recovery = if browser_mode {
                    json!({ "scoped_browser": true })
                } else {
                    let mut store = contexts.lock().unwrap_or_else(|e| e.into_inner());
                    store
                        .current_mut()
                        .command(&json!({ "operation": "read" }), &session_id)
                        .unwrap_or(Value::Null)
                };

                return Ok(json!({
                    "execution_status": "failed",
                    "verification": "failed",
                    "error": final_err,
                    "steps": tr.steps,
                    "elapsed_ms": elapsed_ms,
                    "emitted": tr.emitted,
                    "artifacts": tr.artifacts,
                    "runtime_reset": true,
                    "recovery": recovery,
                    "replayed_actions": 0
                }));
            }

            Ok(json!({
                "execution_status": "completed",
                "result": outcome.value.unwrap_or(Value::Null),
                "emitted": tr.emitted,
                "artifacts": tr.artifacts,
                "steps": tr.steps,
                "elapsed_ms": elapsed_ms,
                "metrics": {
                    "native_response_characters": tr.characters,
                    "browser_ms": tr.browser_ms,
                    "output_policy": "selected return/emits only; image bytes excluded",
                    "token_usage": Value::Null
                },
                "state_preserved": true,
                "note": "Completed execution is not proof of task completion. Read explicit postconditions.",
                "replayed_actions": 0
            }))
        })();

        // `finally` cleanup matching `DesktopController.#run` lines 164-177
        {
            let mut stop_guard = self.active_stop.lock().unwrap_or_else(|e| e.into_inner());
            *stop_guard = None;
        }
        if browser_mode {
            backend.end_browser_workflow_activity();
        }

        let mut output_res = run_result;
        if let Some(ref token) = lease_token {
            if backend.is_native_alive() && backend.generation() == lease_generation {
                let release_cancel = CancelToken::new();
                let released = backend
                    .desktop_request(
                        "lease",
                        &json!({ "operation": "end", "token": token }),
                        &release_cancel,
                    )
                    .is_ok();

                if !released {
                    backend.invalidate_native();
                    self.discard_runtime(&runtime_key, &runtime);

                    let recovery = {
                        let mut store = contexts.lock().unwrap_or_else(|e| e.into_inner());
                        store.current_mut().invalidate();
                        if (mutation_sent.load(Ordering::SeqCst)
                            || mutating_in_flight.load(Ordering::SeqCst))
                            && store.current().uncertainty.is_none()
                        {
                            store.current_mut().uncertain(
                                "run",
                                &json!({}),
                                "LEASE_RELEASE_UNKNOWN",
                                None,
                            );
                        }
                        store
                            .current_mut()
                            .command(&json!({ "operation": "read" }), &session_id)
                            .unwrap_or(Value::Null)
                    };

                    if let Ok(Value::Object(ref mut data_map)) = output_res {
                        let already_user_stopped = backend.is_user_stopped()
                            || data_map
                                .get("error")
                                .and_then(|e| e.get("code"))
                                .and_then(Value::as_str)
                                == Some("USER_STOPPED");
                        let lease_err = if already_user_stopped {
                            AgyError::user_stopped(
                                "Escape stopped control; helper/runtime were discarded. Inspect the UI before resuming.",
                            )
                        } else {
                            AgyError::new(
                                "LEASE_RELEASE_UNKNOWN",
                                "Native workflow lease cleanup was not confirmed. Helper/runtime were discarded; inspect UI before continuing.",
                            )
                        };
                        data_map.insert(
                            "execution_status".to_string(),
                            Value::String("failed".to_string()),
                        );
                        data_map.insert(
                            "verification".to_string(),
                            Value::String("failed".to_string()),
                        );
                        data_map.insert(
                            "error".to_string(),
                            serde_json::to_value(lease_err).unwrap_or(Value::Null),
                        );
                        data_map.insert("state_preserved".to_string(), Value::Bool(false));
                        data_map.insert("runtime_reset".to_string(), Value::Bool(true));
                        data_map.insert("recovery".to_string(), recovery);
                    }
                }
            }
        }

        output_res
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Internal workflow step dispatcher threads explicit borrows without allocating an adapter struct per step"
)]
fn dispatch_workflow_step(
    pool: &WorkflowPool,
    backend: &dyn WorkflowBackend,
    contexts: &Mutex<TaskContextStore>,
    trackers: &Mutex<ExecTrackers>,
    mutation_sent: &AtomicBool,
    mutating_in_flight: &AtomicBool,
    cancel: &CancelToken,
    browser_mode: bool,
    max_steps: usize,
    method: &str,
    encoded: &str,
) -> Value {
    {
        let tr = trackers.lock().unwrap_or_else(|e| e.into_inner());
        if tr.latch.is_some() {
            return err_envelope(&AgyError::new(
                "WORKFLOW_HALTED",
                "A previous step failed. No further desktop call was executed.",
            ));
        }
    }

    let latch_and_return = |err: AgyError| -> Value {
        let env = err_envelope(&err);
        let mut tr = trackers.lock().unwrap_or_else(|e| e.into_inner());
        if tr.latch.is_none() {
            tr.latch = Some(err);
        }
        env
    };

    if cancel.is_cancelled() {
        return latch_and_return(AgyError::new("CANCELLED", "Workflow was cancelled."));
    }

    if utf16_len(encoded) > MAX_STEP_ARGS_CHARS {
        return latch_and_return(AgyError::invalid_argument(
            "Step arguments exceed the request budget.",
        ));
    }

    let parameters: Value = match serde_json::from_str(encoded) {
        Ok(val) => val,
        Err(err) => {
            return latch_and_return(AgyError::invalid_argument(err.to_string()));
        }
    };

    if method == "emit" {
        let Some(emit_val) = parameters.get("value") else {
            return latch_and_return(AgyError::invalid_argument("Emit budget exceeded."));
        };
        let Ok(emit_json) = serde_json::to_string(emit_val) else {
            return latch_and_return(AgyError::invalid_argument("Emit budget exceeded."));
        };
        let mut tr = trackers.lock().unwrap_or_else(|e| e.into_inner());
        if utf16_len(&emit_json) > MAX_EMIT_CHARS || tr.emitted.len() >= MAX_EMIT_COUNT {
            let err = AgyError::invalid_argument(
                "Emit budget exceeded (max 8 emits, max 8000 JSON chars per emit). Summarize/filter in JS before calling emit().",
            );
            tr.latch = Some(err.clone());
            return err_envelope(&err);
        }
        tr.emitted.push(emit_val.clone());
        let count = tr.emitted.len();
        return ok_envelope(json!({ "emitted": count }));
    }

    if method == "sleep" {
        let Some(ms) = parameters.get("ms").and_then(Value::as_u64) else {
            return latch_and_return(AgyError::invalid_argument(
                "sleep(ms) requires an integer duration between 0 and 15000 ms.",
            ));
        };
        if ms > 15_000 {
            return latch_and_return(AgyError::invalid_argument(
                "sleep(ms) duration must be <= 15000 ms.",
            ));
        }
        let deadline = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < deadline {
            if cancel.is_cancelled() {
                return latch_and_return(AgyError::new("CANCELLED", "Workflow was cancelled."));
            }
            if backend.is_user_stopped() {
                return latch_and_return(AgyError::user_stopped(
                    "Escape stopped the workflow. Resume only after a new explicit user instruction.",
                ));
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(rem.min(Duration::from_millis(25)));
        }
        return ok_envelope(json!({ "slept_ms": ms }));
    }

    if let Some(sub) = method.strip_prefix("browser:") {
        if !browser_mode {
            return latch_and_return(AgyError::new(
                "BROWSER_NOT_ACTIVE",
                "Start a browser_session before calling browser.* inside workflows.",
            ));
        }
        if !ALLOWED_BROWSER_METHODS.contains(&sub) {
            return latch_and_return(AgyError::invalid_argument(
                "This browser API is unavailable in workflows.",
            ));
        }
        let tool_name = format!("browser_{sub}");
        if let Err(err) = validate_call_by_name(&tool_name, &parameters) {
            return latch_and_return(err);
        }
        if sub == "session"
            && matches!(
                parameters.get("operation").and_then(Value::as_str),
                Some("start" | "end" | "handoff" | "resume_handoff" | "clear_profile")
            )
        {
            return latch_and_return(AgyError::invalid_argument(
                "Browser session lifecycle operations must be direct MCP calls, never workflow steps.",
            ));
        }

        {
            let mut tr = trackers.lock().unwrap_or_else(|e| e.into_inner());
            tr.steps += 1;
            if tr.steps > max_steps {
                let err = AgyError::new("STEP_LIMIT", "Workflow step budget exceeded.");
                tr.latch = Some(err.clone());
                return err_envelope(&err);
            }
            if sub == "capture" && tr.artifacts.len() >= MAX_WORKFLOW_ARTIFACTS {
                let err = AgyError::invalid_argument("Workflow image budget exceeded.");
                tr.latch = Some(err.clone());
                return err_envelope(&err);
            }
        }

        if is_browser_mutating(sub, &parameters) {
            if let Err(err) = backend.begin_browser_workflow_activity(cancel) {
                return latch_and_return(err);
            }
        }

        let started = Instant::now();
        let reply = backend.browser_request(&tool_name, &parameters, cancel);
        trackers.lock().unwrap_or_else(|e| e.into_inner()).browser_ms += started.elapsed().as_millis();
        return match reply {
            Err(err) => latch_and_return(err),
            Ok(data) if data.get("verification").and_then(Value::as_str) == Some("failed") => {
                latch_and_return(AgyError::new(
                    "VERIFICATION_FAILED",
                    "The browser postcondition failed. Observe before choosing another action.",
                ))
            }
            Ok(data) => {
                let mut tr = trackers.lock().unwrap_or_else(|e| e.into_inner());
                let sanitized = strip_artifact_image(data, &mut tr.artifacts);
                if let Ok(s) = serde_json::to_string(&sanitized) {
                    tr.characters += utf16_len(&s);
                }
                ok_envelope(sanitized)
            }
        };
    }

    if browser_mode {
        return latch_and_return(AgyError::new(
            "BROWSER_SCOPE_ACTIVE",
            "This task is scoped to owned browser tabs. Desktop APIs are blocked inside workflows; use browser.* APIs.",
        ));
    }

    if !ALLOWED_DESKTOP_METHODS.contains(&method) {
        return latch_and_return(AgyError::invalid_argument(
            "This API is unavailable in workflows.",
        ));
    }

    let tool_name = format!("desktop_{method}");
    if let Err(err) = validate_call_by_name(&tool_name, &parameters) {
        return latch_and_return(err);
    }

    if method == "system"
        && matches!(
            parameters.get("operation").and_then(Value::as_str),
            Some("control_resume" | "control_start" | "control_end")
        )
    {
        return latch_and_return(AgyError::invalid_argument(
            "Control lifecycle operations must be direct desktop_system calls, never workflow steps.",
        ));
    }

    {
        let mut tr = trackers.lock().unwrap_or_else(|e| e.into_inner());
        tr.steps += 1;
        if tr.steps > max_steps {
            let err = AgyError::new("STEP_LIMIT", "Workflow desktop step budget exceeded.");
            tr.latch = Some(err.clone());
            return err_envelope(&err);
        }

        let is_clipboard_image = method == "system"
            && parameters.get("operation").and_then(Value::as_str) == Some("clipboard_get")
            && (parameters.get("image").and_then(Value::as_bool) == Some(true)
                || matches!(
                    parameters.get("format").and_then(Value::as_str),
                    Some("auto" | "image")
                ));
        if (method == "capture" || is_clipboard_image)
            && tr.artifacts.len() >= MAX_WORKFLOW_ARTIFACTS
        {
            let err = AgyError::invalid_argument("Workflow image budget exceeded.");
            tr.latch = Some(err.clone());
            return err_envelope(&err);
        }
    }

    let is_mut = is_desktop_mutating(method, &parameters);
    if is_mut {
        let has_uncertainty = contexts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .current()
            .uncertainty
            .is_some();
        if has_uncertainty {
            return latch_and_return(AgyError::new(
                "RECONCILIATION_REQUIRED",
                "An earlier action has unresolved delivery. Read the UI and reconcile task context before new input.",
            ));
        }
        mutating_in_flight.store(true, Ordering::SeqCst);
    }

    let reply = pool.call_native(backend, contexts, method, &parameters, cancel);
    mutating_in_flight.store(false, Ordering::SeqCst);

    match reply {
        Err(err) => {
            if is_mut && err.delivery() == Some("unknown") {
                let mut store = contexts.lock().unwrap_or_else(|e| e.into_inner());
                if store.current().uncertainty.is_none() {
                    store
                        .current_mut()
                        .uncertain(method, &parameters, &err.code, Some("unknown"));
                }
            }
            latch_and_return(err)
        }
        Ok(data) if data.get("verification").and_then(Value::as_str) == Some("failed") => {
            if is_mut {
                let delivery = data.get("delivery").and_then(Value::as_str);
                if matches!(delivery, Some("sent" | "unknown")) {
                    let mut store = contexts.lock().unwrap_or_else(|e| e.into_inner());
                    if store.current().uncertainty.is_none() {
                        store.current_mut().uncertain(
                            method,
                            &parameters,
                            "VERIFICATION_FAILED",
                            delivery,
                        );
                    }
                }
            }
            latch_and_return(AgyError::new(
                "VERIFICATION_FAILED",
                "The postcondition failed. Observe before choosing another action.",
            ))
        }
        Ok(data) => {
            if is_mut {
                mutation_sent.store(true, Ordering::SeqCst);
            }
            let mut tr = trackers.lock().unwrap_or_else(|e| e.into_inner());
            let sanitized = strip_artifact_image(data, &mut tr.artifacts);
            if let Ok(s) = serde_json::to_string(&sanitized) {
                tr.characters += utf16_len(&s);
            }
            ok_envelope(sanitized)
        }
    }
}

fn strip_artifact_image(data: Value, artifacts: &mut Vec<Value>) -> Value {
    let Value::Object(mut map) = data else {
        return data;
    };
    if let Some(Value::String(img_b64)) = map.remove("image") {
        let idx = artifacts.len();
        artifacts.push(json!({ "image": img_b64 }));
        let mut rebuilt = Map::with_capacity(map.len() + 1);
        for (k, v) in map {
            rebuilt.insert(k, v);
        }
        rebuilt.insert("image_index".to_string(), json!(idx));
        return Value::Object(rebuilt);
    }
    Value::Object(map)
}
