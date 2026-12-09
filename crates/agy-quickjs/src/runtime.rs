use crate::bootstrap::BOOTSTRAP_JS;
use crate::ffi::{BridgeReply, EngineCallbacks, QjsEngine};
use agy_protocol::{err_envelope, result_to_envelope, AgyError, AgyResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const DEFAULT_MEMORY_LIMIT_BYTES: usize = 32 * 1024 * 1024;
pub const DEFAULT_MAX_STACK_BYTES: usize = 1024 * 1024;
pub const DEFAULT_TIMEOUT_MS: u64 = 25_000;
pub const MIN_TIMEOUT_MS: u64 = 100;
pub const MAX_TIMEOUT_MS: u64 = 90_000;
pub const MAX_RETURN_CHARS: usize = 16_000;
pub const MAX_ERROR_MESSAGE_CHARS: usize = 1_000;

pub const WORKFLOW_INTERRUPTED_MESSAGE: &str =
    "Workflow was interrupted. Inspect current UI before any further input; no action was retried.";
pub const WORKFLOW_EXITED_MESSAGE: &str =
    "The isolated runtime stopped. Its variables were discarded; no action was retried.";

pub(crate) fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

pub(crate) fn truncate_utf16(s: &str, max_units: usize) -> String {
    let mut units = 0usize;
    let mut byte_end = 0usize;
    for ch in s.chars() {
        let len16 = ch.len_utf16();
        if units + len16 > max_units {
            break;
        }
        units += len16;
        byte_end += ch.len_utf8();
    }
    s[..byte_end].to_string()
}

type CancelHook = Box<dyn FnOnce() + Send + 'static>;

#[derive(Default)]
struct CancelInner {
    cancelled: AtomicBool,
    hooks: Mutex<Vec<Option<CancelHook>>>,
    children: Mutex<Vec<Weak<CancelInner>>>,
}

impl CancelInner {
    fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            hooks: Mutex::new(Vec::new()),
            children: Mutex::new(Vec::new()),
        }
    }

    fn trigger(&self) {
        if self.cancelled.swap(true, Ordering::SeqCst) {
            return;
        }
        let hooks: Vec<CancelHook> = {
            let mut guard = self.hooks.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain(..).flatten().collect()
        };
        for hook in hooks {
            hook();
        }
        let children: Vec<Arc<CancelInner>> = {
            let mut guard = self.children.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain(..).filter_map(|w| w.upgrade()).collect()
        };
        for child in children {
            child.trigger();
        }
    }
}

/// Cooperative + reactive cancellation token (Rust equivalent of `AbortController` / `AbortSignal`).
#[derive(Clone, Default)]
pub struct CancelToken {
    inner: Arc<CancelInner>,
}

impl std::fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(CancelInner::new()),
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    pub fn cancel(&self) {
        self.inner.trigger();
    }

    /// Creates a child token that cancels automatically if `self` cancels,
    /// while allowing independent child cancellation without cancelling `self`.
    pub fn child(&self) -> Self {
        let child = Self::new();
        if self.is_cancelled() {
            child.cancel();
            return child;
        }
        {
            let mut guard = self
                .inner
                .children
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.retain(|w| w.strong_count() > 0);
            guard.push(Arc::downgrade(&child.inner));
        }
        if self.is_cancelled() {
            child.cancel();
        }
        child
    }

    pub(crate) fn register_hook(&self, hook: CancelHook) -> Option<usize> {
        if self.is_cancelled() {
            hook();
            return None;
        }
        let idx = {
            let mut guard = self.inner.hooks.lock().unwrap_or_else(|e| e.into_inner());
            let idx = guard.len();
            guard.push(Some(hook));
            idx
        };
        if self.is_cancelled() {
            let maybe_hook = {
                let mut guard = self.inner.hooks.lock().unwrap_or_else(|e| e.into_inner());
                guard.get_mut(idx).and_then(Option::take)
            };
            if let Some(h) = maybe_hook {
                h();
            }
            return None;
        }
        Some(idx)
    }

    pub(crate) fn unregister_hook(&self, idx: Option<usize>) {
        if let Some(i) = idx {
            let mut guard = self.inner.hooks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = guard.get_mut(i) {
                *slot = None;
            }
        }
    }
}

/// Options controlling a single `WorkflowRuntime::run` execution.
#[derive(Debug, Clone)]
pub struct RunOptions {
    pub timeout_ms: u64,
    pub cancel: Option<CancelToken>,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            timeout_ms: DEFAULT_TIMEOUT_MS,
            cancel: None,
        }
    }
}

impl RunOptions {
    pub fn with_timeout_ms(timeout_ms: u64) -> Self {
        Self {
            timeout_ms,
            cancel: None,
        }
    }

    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = Some(cancel);
        self
    }
}

/// Result of executing a QuickJS workflow script inside `WorkflowRuntime`,
/// matching `{ ok: true, value }` / `{ ok: false, error: { code, message, details } }`
/// in `src/workflow-runtime.mjs` and `src/runtime-worker.mjs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowOutcome {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<AgyError>,
}

impl WorkflowOutcome {
    pub fn ok(value: Value) -> Self {
        Self {
            ok: true,
            value: Some(value),
            error: None,
        }
    }

    pub fn err(error: AgyError) -> Self {
        Self {
            ok: false,
            value: None,
            error: Some(error),
        }
    }

    pub fn interrupted(code: &str) -> Self {
        Self::err(AgyError::new(code, WORKFLOW_INTERRUPTED_MESSAGE))
    }

    pub fn exited() -> Self {
        Self::err(AgyError::new("RUNTIME_EXITED", WORKFLOW_EXITED_MESSAGE))
    }

    pub fn into_result(self) -> AgyResult<Value> {
        if self.ok {
            Ok(self.value.unwrap_or(Value::Null))
        } else {
            Err(self
                .error
                .unwrap_or_else(|| AgyError::new("SCRIPT_ERROR", "Unknown workflow failure.")))
        }
    }

    pub fn to_envelope(&self) -> Value {
        if self.ok {
            json!({
                "ok": true,
                "value": self.value.clone().unwrap_or(Value::Null),
            })
        } else {
            err_envelope(
                self.error
                    .as_ref()
                    .unwrap_or(&AgyError::new("SCRIPT_ERROR", "Unknown workflow failure.")),
            )
        }
    }
}

struct InterruptControl {
    origin: Instant,
    deadline_ns: AtomicU64,
    aborted: AtomicBool,
    run_cancelled: AtomicBool,
}

impl InterruptControl {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
            deadline_ns: AtomicU64::new(u64::MAX),
            aborted: AtomicBool::new(false),
            run_cancelled: AtomicBool::new(false),
        }
    }

    #[inline]
    fn now_ns(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_nanos()).unwrap_or(u64::MAX - 1)
    }

    fn arm_deadline(&self, duration: Duration) -> Instant {
        self.run_cancelled.store(false, Ordering::SeqCst);
        let now = Instant::now();
        let target = now.checked_add(duration).unwrap_or(now);
        let target_ns = u64::try_from(target.saturating_duration_since(self.origin).as_nanos())
            .unwrap_or(u64::MAX - 1);
        self.deadline_ns.store(target_ns, Ordering::SeqCst);
        target
    }

    fn clear_deadline(&self) {
        self.deadline_ns.store(u64::MAX, Ordering::SeqCst);
        self.run_cancelled.store(false, Ordering::SeqCst);
    }

    #[inline]
    fn is_deadline_reached(&self) -> bool {
        self.now_ns() >= self.deadline_ns.load(Ordering::Relaxed)
    }

    #[inline]
    fn should_interrupt(&self) -> bool {
        self.aborted.load(Ordering::Relaxed)
            || self.run_cancelled.load(Ordering::Relaxed)
            || self.is_deadline_reached()
    }
}

enum LoopEvent {
    Call {
        id: u64,
        method: String,
        args_json: String,
    },
    DispatchReply {
        id: u64,
        reply_json: String,
    },
    Done(WorkflowOutcome),
    Cancelled,
    Closed,
}

struct QjsRunRequest {
    code: String,
    event_tx: Sender<LoopEvent>,
    reply_rx: Receiver<(u64, String)>,
}

struct ActiveRunChannels {
    code_event_tx: Sender<LoopEvent>,
    reply_rx: Receiver<(u64, String)>,
}

struct RuntimeInner {
    cmd_tx: Option<Sender<QjsRunRequest>>,
    active_event_tx: Option<Sender<LoopEvent>>,
    active_reply_tx: Option<Sender<(u64, String)>>,
    worker_handle: Option<JoinHandle<()>>,
    init_error: Option<String>,
}

/// Isolated QuickJS VM worker owning a 32 MiB RAM heap and persistent `globalThis.state`.
///
/// Ported 1-to-1 from `src/workflow-runtime.mjs` + `src/runtime-worker.mjs`.
/// Guest state is never written to disk and is destroyed immediately on `close()` or `Drop`.
pub struct WorkflowRuntime {
    inner: Mutex<RuntimeInner>,
    interrupt: Arc<InterruptControl>,
    running: AtomicBool,
    closed: AtomicBool,
}

impl Default for WorkflowRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for WorkflowRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkflowRuntime")
            .field("closed", &self.is_closed())
            .field("running", &self.is_running())
            .finish()
    }
}

impl WorkflowRuntime {
    pub fn new() -> Self {
        Self::with_limits(DEFAULT_MEMORY_LIMIT_BYTES, DEFAULT_MAX_STACK_BYTES)
    }

    pub fn with_limits(memory_limit_bytes: usize, max_stack_bytes: usize) -> Self {
        let interrupt = Arc::new(InterruptControl::new());
        let (cmd_tx, cmd_rx) = mpsc::channel::<QjsRunRequest>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

        let worker_interrupt = Arc::clone(&interrupt);
        let spawn_result = thread::Builder::new()
            .name("agy-quickjs-vm".to_string())
            .stack_size(4 * 1024 * 1024)
            .spawn(move || {
                qjs_worker_main(
                    memory_limit_bytes,
                    max_stack_bytes,
                    worker_interrupt,
                    cmd_rx,
                    ready_tx,
                );
            });

        match spawn_result {
            Ok(handle) => match ready_rx.recv() {
                Ok(Ok(())) => Self {
                    inner: Mutex::new(RuntimeInner {
                        cmd_tx: Some(cmd_tx),
                        active_event_tx: None,
                        active_reply_tx: None,
                        worker_handle: Some(handle),
                        init_error: None,
                    }),
                    interrupt,
                    running: AtomicBool::new(false),
                    closed: AtomicBool::new(false),
                },
                Ok(Err(err)) => {
                    let _ = handle.join();
                    Self {
                        inner: Mutex::new(RuntimeInner {
                            cmd_tx: None,
                            active_event_tx: None,
                            active_reply_tx: None,
                            worker_handle: None,
                            init_error: Some(err),
                        }),
                        interrupt,
                        running: AtomicBool::new(false),
                        closed: AtomicBool::new(true),
                    }
                }
                Err(_) => {
                    let _ = handle.join();
                    Self {
                        inner: Mutex::new(RuntimeInner {
                            cmd_tx: None,
                            active_event_tx: None,
                            active_reply_tx: None,
                            worker_handle: None,
                            init_error: Some("QuickJS worker exited during startup.".to_string()),
                        }),
                        interrupt,
                        running: AtomicBool::new(false),
                        closed: AtomicBool::new(true),
                    }
                }
            },
            Err(err) => Self {
                inner: Mutex::new(RuntimeInner {
                    cmd_tx: None,
                    active_event_tx: None,
                    active_reply_tx: None,
                    worker_handle: None,
                    init_error: Some(format!("Failed to spawn QuickJS worker thread: {err}")),
                }),
                interrupt,
                running: AtomicBool::new(false),
                closed: AtomicBool::new(true),
            },
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Terminates the isolated QuickJS worker and frees its entire 32 MiB heap immediately.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.interrupt.aborted.store(true, Ordering::SeqCst);
        self.interrupt.run_cancelled.store(true, Ordering::SeqCst);

        let handle = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.cmd_tx = None;
            guard.active_reply_tx = None;
            if let Some(ev_tx) = guard.active_event_tx.take() {
                let _ = ev_tx.send(LoopEvent::Closed);
            }
            guard.worker_handle.take()
        };

        if let Some(h) = handle {
            if h.thread().id() != thread::current().id() {
                let _ = h.join();
            }
        }
    }

    /// Executes `code` inside the persistent QuickJS sandbox with preemptible host dispatch.
    ///
    /// `dispatch` receives `(method, args_json)` and returns a standard envelope `Value`
    /// (`{ "ok": true, "data": ... }` or `{ "ok": false, "error": { "code", "message", "details" } }`).
    /// Because `dispatch` runs on an isolated dispatch channel, wall-clock `timeout_ms` and
    /// `CancelToken` interrupt immediately even if `dispatch` is blocked waiting on host I/O.
    pub fn run<F>(&self, code: &str, options: RunOptions, dispatch: F) -> WorkflowOutcome
    where
        F: FnMut(&str, &str) -> Value + Send + 'static,
    {
        if self.is_closed() {
            let init_err = self
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .init_error
                .clone();
            if init_err.is_some() {
                return WorkflowOutcome::exited();
            }
            return WorkflowOutcome::err(AgyError::new(
                "RUNTIME_CLOSED",
                "Runtime is closed or busy.",
            ));
        }

        if self
            .running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return WorkflowOutcome::err(AgyError::new(
                "RUNTIME_BUSY",
                "Runtime is closed or busy.",
            ));
        }

        struct RunCleanup<'a> {
            runtime: &'a WorkflowRuntime,
            cancel: Option<CancelToken>,
            hook_idx: Option<usize>,
        }
        impl Drop for RunCleanup<'_> {
            fn drop(&mut self) {
                if let Some(ref c) = self.cancel {
                    c.unregister_hook(self.hook_idx);
                }
                {
                    let mut guard = self.runtime.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard.active_event_tx = None;
                    guard.active_reply_tx = None;
                }
                self.runtime.interrupt.clear_deadline();
                self.runtime.running.store(false, Ordering::SeqCst);
            }
        }

        let mut cleanup = RunCleanup {
            runtime: self,
            cancel: options.cancel.clone(),
            hook_idx: None,
        };

        if let Some(ref cancel) = options.cancel {
            if cancel.is_cancelled() {
                self.close();
                return WorkflowOutcome::interrupted("CANCELLED");
            }
        }

        let timeout_ms = options.timeout_ms.max(1);
        let deadline = self
            .interrupt
            .arm_deadline(Duration::from_millis(timeout_ms));

        let (event_tx, event_rx) = mpsc::channel::<LoopEvent>();
        let (reply_tx, reply_rx) = mpsc::channel::<(u64, String)>();

        if let Some(ref cancel) = options.cancel {
            let cancel_event_tx = event_tx.clone();
            let cancel_interrupt = Arc::clone(&self.interrupt);
            cleanup.hook_idx = cancel.register_hook(Box::new(move || {
                cancel_interrupt.run_cancelled.store(true, Ordering::SeqCst);
                let _ = cancel_event_tx.send(LoopEvent::Cancelled);
            }));
            if cancel.is_cancelled() {
                self.close();
                return WorkflowOutcome::interrupted("CANCELLED");
            }
        }

        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(cmd_tx) = guard.cmd_tx.clone() else {
                drop(guard);
                self.close();
                return WorkflowOutcome::exited();
            };
            guard.active_event_tx = Some(event_tx.clone());
            guard.active_reply_tx = Some(reply_tx);
            if cmd_tx
                .send(QjsRunRequest {
                    code: code.to_string(),
                    event_tx: event_tx.clone(),
                    reply_rx,
                })
                .is_err()
            {
                drop(guard);
                self.close();
                return WorkflowOutcome::exited();
            }
        }

        let mut dispatch_opt = Some(dispatch);
        let mut lazy_disp_tx: Option<Sender<(u64, String, String)>> = None;

        loop {
            let now = Instant::now();
            let Some(remaining) = deadline.checked_duration_since(now) else {
                self.close();
                return WorkflowOutcome::interrupted("RUNTIME_TIMEOUT");
            };

            match event_rx.recv_timeout(remaining) {
                Ok(LoopEvent::Call {
                    id,
                    method,
                    args_json,
                }) => {
                    let disp_tx = match lazy_disp_tx {
                        Some(ref tx) => tx,
                        None => {
                            let Some(mut disp_fn) = dispatch_opt.take() else {
                                self.close();
                                return WorkflowOutcome::exited();
                            };
                            let (tx, rx) = mpsc::channel::<(u64, String, String)>();
                            let ev_tx = event_tx.clone();
                            let _ = thread::Builder::new()
                                .name("agy-qjs-dispatch".to_string())
                                .spawn(move || {
                                    while let Ok((call_id, m, a)) = rx.recv() {
                                        let reply_json =
                                            invoke_dispatch_safely(&mut disp_fn, &m, &a);
                                        if ev_tx
                                            .send(LoopEvent::DispatchReply {
                                                id: call_id,
                                                reply_json,
                                            })
                                            .is_err()
                                        {
                                            break;
                                        }
                                    }
                                });
                            lazy_disp_tx.insert(tx)
                        }
                    };
                    if disp_tx.send((id, method, args_json)).is_err() {
                        self.close();
                        return WorkflowOutcome::exited();
                    }
                }
                Ok(LoopEvent::DispatchReply { id, reply_json }) => {
                    let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(ref tx) = guard.active_reply_tx {
                        let _ = tx.send((id, reply_json));
                    }
                }
                Ok(LoopEvent::Done(outcome)) => {
                    return outcome;
                }
                Ok(LoopEvent::Cancelled) => {
                    self.close();
                    return WorkflowOutcome::interrupted("CANCELLED");
                }
                Ok(LoopEvent::Closed) => {
                    let code = if options
                        .cancel
                        .as_ref()
                        .is_some_and(CancelToken::is_cancelled)
                    {
                        "CANCELLED"
                    } else {
                        "RUNTIME_EXITED"
                    };
                    if code == "CANCELLED" {
                        return WorkflowOutcome::interrupted("CANCELLED");
                    }
                    return WorkflowOutcome::exited();
                }
                Err(RecvTimeoutError::Timeout) => {
                    self.close();
                    return WorkflowOutcome::interrupted("RUNTIME_TIMEOUT");
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.close();
                    return WorkflowOutcome::exited();
                }
            }
        }
    }

    /// Convenience wrapper accepting a `Result<Value, AgyError>` dispatcher where arguments
    /// are pre-parsed into `serde_json::Value`.
    pub fn run_result<F>(&self, code: &str, options: RunOptions, mut dispatch: F) -> WorkflowOutcome
    where
        F: FnMut(&str, &Value) -> AgyResult<Value> + Send + 'static,
    {
        self.run(
            code,
            options,
            move |method, args_json| match serde_json::from_str::<Value>(args_json) {
                Ok(args) => result_to_envelope(&dispatch(method, &args)),
                Err(err) => err_envelope(&AgyError::invalid_argument(format!(
                    "Invalid workflow step JSON arguments: {err}"
                ))),
            },
        )
    }

    /// Same QuickJS sandbox execution as [`WorkflowRuntime::run`], but executes `dispatch`
    /// directly on the caller thread so `dispatch` may borrow local stack state (`'a`).
    pub fn run_borrowed<'a, F>(
        &self,
        code: &str,
        options: RunOptions,
        mut dispatch: F,
    ) -> WorkflowOutcome
    where
        F: FnMut(&str, &str) -> Value + 'a,
    {
        if self.is_closed() {
            return WorkflowOutcome::err(AgyError::new(
                "RUNTIME_CLOSED",
                "Runtime is closed or busy.",
            ));
        }

        if self
            .running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return WorkflowOutcome::err(AgyError::new(
                "RUNTIME_BUSY",
                "Runtime is closed or busy.",
            ));
        }

        struct BorrowedCleanup<'b> {
            runtime: &'b WorkflowRuntime,
            cancel: Option<CancelToken>,
            hook_idx: Option<usize>,
        }
        impl Drop for BorrowedCleanup<'_> {
            fn drop(&mut self) {
                if let Some(ref c) = self.cancel {
                    c.unregister_hook(self.hook_idx);
                }
                {
                    let mut guard = self.runtime.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard.active_event_tx = None;
                    guard.active_reply_tx = None;
                }
                self.runtime.interrupt.clear_deadline();
                self.runtime.running.store(false, Ordering::SeqCst);
            }
        }

        let mut cleanup = BorrowedCleanup {
            runtime: self,
            cancel: options.cancel.clone(),
            hook_idx: None,
        };

        if let Some(ref cancel) = options.cancel {
            if cancel.is_cancelled() {
                self.close();
                return WorkflowOutcome::interrupted("CANCELLED");
            }
        }

        let timeout_ms = options.timeout_ms.max(1);
        let deadline = self
            .interrupt
            .arm_deadline(Duration::from_millis(timeout_ms));

        let (event_tx, event_rx) = mpsc::channel::<LoopEvent>();
        let (reply_tx, reply_rx) = mpsc::channel::<(u64, String)>();

        if let Some(ref cancel) = options.cancel {
            let cancel_event_tx = event_tx.clone();
            let cancel_interrupt = Arc::clone(&self.interrupt);
            cleanup.hook_idx = cancel.register_hook(Box::new(move || {
                cancel_interrupt.run_cancelled.store(true, Ordering::SeqCst);
                let _ = cancel_event_tx.send(LoopEvent::Cancelled);
            }));
            if cancel.is_cancelled() {
                self.close();
                return WorkflowOutcome::interrupted("CANCELLED");
            }
        }

        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(cmd_tx) = guard.cmd_tx.clone() else {
                drop(guard);
                self.close();
                return WorkflowOutcome::exited();
            };
            guard.active_event_tx = Some(event_tx.clone());
            guard.active_reply_tx = Some(reply_tx);
            if cmd_tx
                .send(QjsRunRequest {
                    code: code.to_string(),
                    event_tx,
                    reply_rx,
                })
                .is_err()
            {
                drop(guard);
                self.close();
                return WorkflowOutcome::exited();
            }
        }

        loop {
            let now = Instant::now();
            let Some(remaining) = deadline.checked_duration_since(now) else {
                self.close();
                return WorkflowOutcome::interrupted("RUNTIME_TIMEOUT");
            };

            match event_rx.recv_timeout(remaining) {
                Ok(LoopEvent::Call {
                    id,
                    method,
                    args_json,
                }) => {
                    let reply_json = invoke_dispatch_safely(&mut dispatch, &method, &args_json);
                    if Instant::now() >= deadline {
                        self.close();
                        return WorkflowOutcome::interrupted("RUNTIME_TIMEOUT");
                    }
                    if options
                        .cancel
                        .as_ref()
                        .is_some_and(CancelToken::is_cancelled)
                    {
                        self.close();
                        return WorkflowOutcome::interrupted("CANCELLED");
                    }
                    let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(ref tx) = guard.active_reply_tx {
                        let _ = tx.send((id, reply_json));
                    }
                }
                Ok(LoopEvent::DispatchReply { id, reply_json }) => {
                    let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(ref tx) = guard.active_reply_tx {
                        let _ = tx.send((id, reply_json));
                    }
                }
                Ok(LoopEvent::Done(outcome)) => return outcome,
                Ok(LoopEvent::Cancelled) => {
                    self.close();
                    return WorkflowOutcome::interrupted("CANCELLED");
                }
                Ok(LoopEvent::Closed) => {
                    if options
                        .cancel
                        .as_ref()
                        .is_some_and(CancelToken::is_cancelled)
                    {
                        return WorkflowOutcome::interrupted("CANCELLED");
                    }
                    return WorkflowOutcome::exited();
                }
                Err(RecvTimeoutError::Timeout) => {
                    self.close();
                    return WorkflowOutcome::interrupted("RUNTIME_TIMEOUT");
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.close();
                    return WorkflowOutcome::exited();
                }
            }
        }
    }
}

impl Drop for WorkflowRuntime {
    fn drop(&mut self) {
        self.close();
    }
}

fn invoke_dispatch_safely<F>(dispatch: &mut F, method: &str, args_json: &str) -> String
where
    F: FnMut(&str, &str) -> Value,
{
    let reply_val = match catch_unwind(AssertUnwindSafe(|| dispatch(method, args_json))) {
        Ok(val) => val,
        Err(payload) => {
            let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "Host dispatch panicked.".to_string()
            };
            err_envelope(&AgyError::new("RUNTIME_ERROR", msg))
        }
    };
    serde_json::to_string(&reply_val).unwrap_or_else(|_| {
        r#"{"ok":false,"error":{"code":"RUNTIME_ERROR","message":"Failed to serialize host reply."}}"#
            .to_string()
    })
}

fn qjs_worker_main(
    memory_limit_bytes: usize,
    max_stack_bytes: usize,
    interrupt: Arc<InterruptControl>,
    cmd_rx: Receiver<QjsRunRequest>,
    ready_tx: Sender<Result<(), String>>,
) {
    let active_channels: Rc<RefCell<Option<ActiveRunChannels>>> = Rc::new(RefCell::new(None));
    let mut next_call_id: u64 = 0;

    let cb_interrupt = Arc::clone(&interrupt);
    let cb_dispatch_interrupt = Arc::clone(&interrupt);
    let cb_channels = Rc::clone(&active_channels);

    let callbacks = EngineCallbacks {
        should_interrupt: Box::new(move || cb_interrupt.should_interrupt()),
        dispatch_call: Box::new(move |method, args_json| {
            if cb_dispatch_interrupt.should_interrupt() {
                return BridgeReply::Interrupted;
            }
            next_call_id = next_call_id.wrapping_add(1);
            let id = next_call_id;

            let borrow = cb_channels.borrow();
            let Some(ref channels) = *borrow else {
                return BridgeReply::Interrupted;
            };
            if channels
                .code_event_tx
                .send(LoopEvent::Call {
                    id,
                    method: method.to_string(),
                    args_json: args_json.to_string(),
                })
                .is_err()
            {
                return BridgeReply::Interrupted;
            }

            loop {
                match channels.reply_rx.recv() {
                    Ok((reply_id, reply_json)) => {
                        if cb_dispatch_interrupt.aborted.load(Ordering::Relaxed)
                            || cb_dispatch_interrupt.run_cancelled.load(Ordering::Relaxed)
                        {
                            return BridgeReply::Interrupted;
                        }
                        if reply_id == id {
                            return BridgeReply::Json(reply_json);
                        }
                    }
                    Err(_) => return BridgeReply::Interrupted,
                }
            }
        }),
    };

    let mut engine =
        match QjsEngine::new(memory_limit_bytes, max_stack_bytes, BOOTSTRAP_JS, callbacks) {
            Ok(eng) => {
                let _ = ready_tx.send(Ok(()));
                eng
            }
            Err(err) => {
                let _ = ready_tx.send(Err(err));
                return;
            }
        };

    while let Ok(req) = cmd_rx.recv() {
        if interrupt.aborted.load(Ordering::SeqCst) {
            break;
        }
        let done_tx = req.event_tx.clone();
        *active_channels.borrow_mut() = Some(ActiveRunChannels {
            code_event_tx: req.event_tx,
            reply_rx: req.reply_rx,
        });

        let eval_res = engine.eval_workflow(&req.code);
        *active_channels.borrow_mut() = None;

        if interrupt.aborted.load(Ordering::SeqCst) {
            break;
        }

        let outcome = match eval_res {
            Ok(encoded) => {
                if utf16_len(&encoded) > MAX_RETURN_CHARS {
                    let code = if interrupt.is_deadline_reached() {
                        "RUNTIME_TIMEOUT"
                    } else {
                        "SCRIPT_ERROR"
                    };
                    WorkflowOutcome::err(AgyError::new(
                        code,
                        "Return value exceeds 16000 characters. Select the fields needed for the next decision.",
                    ))
                } else {
                    match serde_json::from_str::<Value>(&encoded) {
                        Ok(val) => WorkflowOutcome::ok(val),
                        Err(err) => WorkflowOutcome::err(AgyError::new(
                            "SCRIPT_ERROR",
                            truncate_utf16(&err.to_string(), MAX_ERROR_MESSAGE_CHARS),
                        )),
                    }
                }
            }
            Err(err_msg) => {
                let code = if interrupt.run_cancelled.load(Ordering::SeqCst) {
                    "CANCELLED"
                } else if interrupt.is_deadline_reached() {
                    "RUNTIME_TIMEOUT"
                } else {
                    "SCRIPT_ERROR"
                };
                if code == "CANCELLED" {
                    WorkflowOutcome::interrupted("CANCELLED")
                } else {
                    WorkflowOutcome::err(AgyError::new(
                        code,
                        truncate_utf16(&err_msg, MAX_ERROR_MESSAGE_CHARS),
                    ))
                }
            }
        };

        let _ = done_tx.send(LoopEvent::Done(outcome));
    }
}
