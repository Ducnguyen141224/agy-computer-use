use crate::args::{arg_flag, arg_number, arg_text};
use crate::native::{
    interactive_desktop, release_owned_input, set_dpi_awareness_per_monitor_v2, InputLease,
};
use crate::state::DesktopEngine;
use crate::uia::UiaContext;
use crate::validation::validate_command;
use agy_protocol::{AgyError, AgyResult, HostBridge, NoopVisionHooks, VisionHooks};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CoIncrementMTAUsage, CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, PeekMessageW, TranslateMessage, MSG,
    PM_REMOVE, WINDOW_EX_STYLE, WINDOW_STYLE,
};

pub fn is_control_mutation(method: &str, args: &Value) -> bool {
    if args.get("open").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if matches!(method, "act" | "batch") {
        return true;
    }
    if method == "system" {
        let op = args
            .get("operation")
            .and_then(Value::as_str)
            .unwrap_or("status");
        return !matches!(
            op,
            "status"
                | "permissions"
                | "version"
                | "list_apps"
                | "list_displays"
                | "window_info"
                | "clipboard_get"
                | "list_surfaces"
                | "list_notifications"
                | "cursor_status"
                | "cursor_config"
                | "cursor_remove"
                | "control_status"
                | "control_resume"
                | "control_stop"
                | "control_start"
                | "control_end"
        );
    }
    false
}

fn is_blocked_when_user_stopped(method: &str, args: &Value) -> bool {
    if args.get("open").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if matches!(method, "act" | "batch") {
        return true;
    }
    if method == "read" && args.get("operation").and_then(Value::as_str) == Some("collect") {
        return true;
    }
    if matches!(method, "lease" | "presentation")
        && matches!(
            args.get("operation").and_then(Value::as_str),
            Some("begin" | "begin_desktop")
        )
    {
        return true;
    }
    if method == "system" {
        let op = args
            .get("operation")
            .and_then(Value::as_str)
            .unwrap_or("status");
        return !matches!(
            op,
            "status"
                | "permissions"
                | "version"
                | "control_status"
                | "control_stop"
                | "control_resume"
                | "control_end"
                | "list_apps"
                | "list_displays"
                | "window_info"
                | "clipboard_get"
                | "list_surfaces"
                | "list_notifications"
                | "cursor_status"
        );
    }
    false
}

fn internal_browser_ocr(args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value> {
    if !args.is_object() {
        return Err(AgyError::invalid_argument("Invalid internal OCR request."));
    }
    let Some(b64) = arg_text(args, "png_base64", 24_000_000)? else {
        return Err(AgyError::invalid_argument("png_base64 is required."));
    };
    let bytes = BASE64
        .decode(b64)
        .map_err(|_| AgyError::invalid_argument("Invalid base64 PNG payload."))?;
    let lang = arg_text(args, "language", 40)?;
    let timeout_ms = arg_number(args, "timeout_ms", 4000, 200, 8000)? as u32;
    hooks.ocr_png(&bytes, lang.as_deref(), timeout_ms)
}

impl DesktopEngine {
    pub fn dispatch_inner(
        &mut self,
        method: &str,
        args: &Value,
        hooks: &dyn VisionHooks,
        in_batch: bool,
    ) -> AgyResult<Value> {
        if let Some(ref wl) = self.workflow_lease {
            if Instant::now() >= wl.deadline {
                self.release_workflow_lease(hooks);
                return Err(AgyError::new(
                    "WORKFLOW_EXPIRED",
                    "Workflow lease expired. Inspect UI; no action was retried.",
                ));
            }
        }

        if hooks.is_user_stopped() && is_blocked_when_user_stopped(method, args) {
            return Err(AgyError::with_details(
                "USER_STOPPED",
                "Escape stopped control. Resume only after a new explicit user instruction.",
                json!({ "delivery": "not_sent" }),
            ));
        }

        if method == "lease" {
            return self.workflow_lease(args, hooks);
        }
        if method == "presentation" {
            return hooks.presentation_request(args);
        }
        if method == "ocr" {
            return internal_browser_ocr(args, hooks);
        }

        self.prune();
        validate_command(method, args)?;

        let op_str = arg_text(args, "operation", 60)?;
        let needs_input_lease = !in_batch
            && self.workflow_lease.is_none()
            && (is_control_mutation(method, args)
                || (method == "read" && op_str.as_deref() == Some("collect")));
        let _input_lease = if needs_input_lease {
            Some(InputLease::acquire()?)
        } else {
            None
        };

        let is_metadata = method == "system"
            && matches!(
                op_str.as_deref().unwrap_or("status"),
                "status"
                    | "permissions"
                    | "version"
                    | "control_status"
                    | "control_stop"
                    | "control_resume"
                    | "control_end"
            );
        if !is_metadata {
            if !self.allow_current_desktop_for_testing && !interactive_desktop() {
                return Err(AgyError::new(
                    "DESKTOP_UNAVAILABLE",
                    "The default interactive desktop is unavailable, locked, or differs from the helper desktop.",
                ));
            }
            let _ = hooks.control_request("touch_armed", &json!({ "operation": "touch_armed" }));
        }

        let is_bg_act = method == "act" && arg_flag(args, "background", false).unwrap_or(false);
        let wants_overlay = !in_batch
            && method != "batch"
            && !is_bg_act
            && (is_control_mutation(method, args)
                || (method == "read" && op_str.as_deref() == Some("collect")));

        let mut activity_token: Option<String> = None;
        if wants_overlay {
            self.ensure_workflow_presentation(hooks);
            if let Ok(pres) = hooks.presentation_request(&json!({ "operation": "begin_desktop" })) {
                activity_token = pres
                    .get("token")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
        }

        let res = match method {
            "windows" => self.list_windows(args, hooks),
            "observe" => self.observe(args, false, hooks),
            "find" => self.observe(args, true, hooks),
            "act" => self.act(args, hooks),
            "capture" => self.capture(args, hooks),
            "system" => self.system_operation(args, hooks),
            "query" => self.query(args, hooks),
            "read" => self.read_text(args, hooks),
            "batch" => self.batch(args, hooks),
            "session" => self.session(args, hooks),
            _ => Err(AgyError::invalid_argument("Unknown desktop operation.")),
        };

        if let Some(tok) = activity_token {
            let _ = hooks.presentation_request(&json!({
                "operation": "end",
                "token": tok
            }));
        }

        res
    }

    pub fn shutdown_cleanup(&mut self, hooks: &dyn VisionHooks) {
        self.release_workflow_lease(hooks);
        let _ = hooks.control_request("control_end", &json!({ "operation": "control_end" }));
        release_owned_input();
        self.clear_watches();
    }
}

enum HookCall {
    CaptureWindow {
        hwnd: isize,
        window_id: String,
        params: Value,
    },
    CaptureDisplay {
        display_id: String,
        params: Value,
    },
    OcrPng {
        png_bytes: Vec<u8>,
        language: Option<String>,
        timeout_ms: u32,
    },
    OcrWindow {
        hwnd: isize,
        window_id: String,
        params: Value,
    },
    PresentationRequest {
        params: Value,
    },
    ControlRequest {
        operation: String,
        params: Value,
    },
    IsUserStopped,
    ClearUserStopped,
    OwnsOverlayWindow {
        hwnd: isize,
    },
}

enum HookReply {
    ValueResult(AgyResult<Value>),
    Bool(bool),
    Unit,
}

enum WorkerStep {
    CallHook(HookCall),
    Finished(AgyResult<Value>),
}

enum StaCommand {
    Dispatch {
        method: String,
        args: Value,
        step_tx: Sender<WorkerStep>,
        reply_rx: Receiver<HookReply>,
    },
    Shutdown,
}

struct StaHookBridge {
    step_tx: Sender<WorkerStep>,
    reply_rx: Receiver<HookReply>,
}

impl StaHookBridge {
    fn ask(&self, call: HookCall) -> Option<HookReply> {
        self.step_tx.send(WorkerStep::CallHook(call)).ok()?;
        self.reply_rx.recv().ok()
    }
}

// SAFETY: `StaHookBridge` is used strictly synchronously on the single STA worker thread
// during one `Dispatch` call while the caller thread services `step_rx` -> `reply_tx`.
unsafe impl Send for StaHookBridge {}
unsafe impl Sync for StaHookBridge {}

impl VisionHooks for StaHookBridge {
    fn capture_window(&self, hwnd: isize, window_id: &str, params: &Value) -> AgyResult<Value> {
        match self.ask(HookCall::CaptureWindow {
            hwnd,
            window_id: window_id.to_string(),
            params: params.clone(),
        }) {
            Some(HookReply::ValueResult(r)) => r,
            _ => Err(AgyError::new(
                "UI_THREAD_CLOSED",
                "Vision hook bridge closed.",
            )),
        }
    }

    fn capture_display(&self, display_id: &str, params: &Value) -> AgyResult<Value> {
        match self.ask(HookCall::CaptureDisplay {
            display_id: display_id.to_string(),
            params: params.clone(),
        }) {
            Some(HookReply::ValueResult(r)) => r,
            _ => Err(AgyError::new(
                "UI_THREAD_CLOSED",
                "Vision hook bridge closed.",
            )),
        }
    }

    fn ocr_png(
        &self,
        png_bytes: &[u8],
        language: Option<&str>,
        timeout_ms: u32,
    ) -> AgyResult<Value> {
        match self.ask(HookCall::OcrPng {
            png_bytes: png_bytes.to_vec(),
            language: language.map(str::to_string),
            timeout_ms,
        }) {
            Some(HookReply::ValueResult(r)) => r,
            _ => Err(AgyError::new(
                "UI_THREAD_CLOSED",
                "Vision hook bridge closed.",
            )),
        }
    }

    fn ocr_window(&self, hwnd: isize, window_id: &str, params: &Value) -> AgyResult<Value> {
        match self.ask(HookCall::OcrWindow {
            hwnd,
            window_id: window_id.to_string(),
            params: params.clone(),
        }) {
            Some(HookReply::ValueResult(r)) => r,
            _ => Err(AgyError::new(
                "UI_THREAD_CLOSED",
                "Vision hook bridge closed.",
            )),
        }
    }

    fn presentation_request(&self, params: &Value) -> AgyResult<Value> {
        match self.ask(HookCall::PresentationRequest {
            params: params.clone(),
        }) {
            Some(HookReply::ValueResult(r)) => r,
            _ => Err(AgyError::new(
                "UI_THREAD_CLOSED",
                "Vision hook bridge closed.",
            )),
        }
    }

    fn control_request(&self, operation: &str, params: &Value) -> AgyResult<Value> {
        match self.ask(HookCall::ControlRequest {
            operation: operation.to_string(),
            params: params.clone(),
        }) {
            Some(HookReply::ValueResult(r)) => r,
            _ => Err(AgyError::new(
                "UI_THREAD_CLOSED",
                "Vision hook bridge closed.",
            )),
        }
    }

    fn is_user_stopped(&self) -> bool {
        matches!(
            self.ask(HookCall::IsUserStopped),
            Some(HookReply::Bool(true))
        )
    }

    fn clear_user_stopped(&self) {
        let _ = self.ask(HookCall::ClearUserStopped);
    }

    fn owns_overlay_window(&self, hwnd: isize) -> bool {
        matches!(
            self.ask(HookCall::OwnsOverlayWindow { hwnd }),
            Some(HookReply::Bool(true))
        )
    }
}

static MTA_USAGE_PIN: OnceLock<()> = OnceLock::new();

pub fn pin_process_com_mta_usage() {
    MTA_USAGE_PIN.get_or_init(|| {
        // SAFETY: Pins process-wide COM MTA usage so cached WinRT activation factories
        // (`Windows.UI.Notifications`, etc.) never unload when individual STA/MTA threads exit.
        unsafe {
            let _ = CoIncrementMTAUsage();
        }
    });
}

struct StaComAndWindowGuard {
    cmd_hwnd: HWND,
}

impl StaComAndWindowGuard {
    fn init() -> AgyResult<Self> {
        pin_process_com_mta_usage();
        set_dpi_awareness_per_monitor_v2();
        // SAFETY: Initializes this dedicated worker thread in STA COM apartment mode before any COM call.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_err() {
            return Err(AgyError::new(
                "UI_THREAD_ERROR",
                format!("STA CoInitializeEx failed: {hr:?}"),
            ));
        }

        let cls_wide: Vec<u16> = "STATIC\0".encode_utf16().collect();
        let title_wide: Vec<u16> = "AGY shell command\0".encode_utf16().collect();
        // SAFETY: Creates a hidden top-level `STATIC` window on this STA thread for `OpenClipboard` ownership and `SC_TASKLIST`.
        let cmd_hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(cls_wide.as_ptr()),
                PCWSTR(title_wide.as_ptr()),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                None,
            )
        }
        .map_err(|e| {
            // SAFETY: Paired with `CoInitializeEx` on failure path.
            unsafe {
                CoUninitialize();
            }
            AgyError::new(
                "UI_THREAD_ERROR",
                format!("Failed to create STA command window: {e}"),
            )
        })?;

        Ok(Self { cmd_hwnd })
    }
}

impl Drop for StaComAndWindowGuard {
    fn drop(&mut self) {
        if !self.cmd_hwnd.0.is_null() {
            // SAFETY: Destroys STA window on the thread that created it before `CoUninitialize`.
            unsafe {
                let _ = DestroyWindow(self.cmd_hwnd);
            }
        }
        // SAFETY: Balances `CoInitializeEx` on the dedicated STA thread.
        unsafe {
            CoUninitialize();
        }
    }
}

/// Pure-Rust Windows UIA3 Accessibility, Window/Shell Management, Input, Clipboard, and
/// Notification engine running on a dedicated STA COM thread.
pub struct WinCoreService {
    hooks: Arc<dyn VisionHooks>,
    dispatch_gate: Mutex<Sender<StaCommand>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    generation: AtomicU64,
    poisoned: Arc<AtomicBool>,
}

impl WinCoreService {
    /// Starts a new `WinCoreService` with a dedicated STA COM thread (`CUIAutomation8`) and
    /// the provided `VisionHooks` implementation.
    pub fn new(hooks: Arc<dyn VisionHooks>) -> AgyResult<Self> {
        Self::new_internal(hooks, false)
    }

    /// Starts a `WinCoreService` that operates strictly within the calling process's current
    /// Win32 desktop without requiring its name to equal `"Default"` (never calls `SetThreadDesktop`).
    /// Used by automated test runners executing inside an isolated test desktop.
    #[doc(hidden)]
    pub fn new_for_current_desktop_testing(hooks: Arc<dyn VisionHooks>) -> AgyResult<Self> {
        Self::new_internal(hooks, true)
    }

    fn new_internal(
        hooks: Arc<dyn VisionHooks>,
        allow_current_desktop_for_testing: bool,
    ) -> AgyResult<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<StaCommand>();
        let (ready_tx, ready_rx) = mpsc::channel::<AgyResult<()>>();
        let shutdown_hooks = Arc::clone(&hooks);

        let worker = thread::Builder::new()
            .name("agy-win-core-sta".to_string())
            .spawn(move || {
                let sta_guard = match StaComAndWindowGuard::init() {
                    Ok(g) => g,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let uia = match UiaContext::new_on_sta() {
                    Ok(u) => u,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };

                let mut engine = DesktopEngine::new(uia, sta_guard.cmd_hwnd);
                engine.allow_current_desktop_for_testing = allow_current_desktop_for_testing;
                let _ = ready_tx.send(Ok(()));

                loop {
                    // Pump Win32 / COM STA messages every 25ms while idle
                    let mut msg = MSG::default();
                    // SAFETY: Standard STA thread message pump.
                    unsafe {
                        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }

                    match cmd_rx.recv_timeout(Duration::from_millis(25)) {
                        Ok(StaCommand::Dispatch {
                            method,
                            args,
                            step_tx,
                            reply_rx,
                        }) => {
                            let bridge = StaHookBridge {
                                step_tx: step_tx.clone(),
                                reply_rx,
                            };
                            let result = engine.dispatch_inner(&method, &args, &bridge, false);
                            let _ = step_tx.send(WorkerStep::Finished(result));
                        }
                        Ok(StaCommand::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                            engine.shutdown_cleanup(shutdown_hooks.as_ref());
                            break;
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                    }
                }
            })
            .map_err(|e| {
                AgyError::new(
                    "UI_THREAD_ERROR",
                    format!("Could not spawn STA thread: {e}"),
                )
            })?;

        match ready_rx.recv_timeout(Duration::from_millis(3000)) {
            Ok(Ok(())) => Ok(Self {
                hooks,
                dispatch_gate: Mutex::new(cmd_tx),
                worker: Mutex::new(Some(worker)),
                generation: AtomicU64::new(1),
                poisoned: Arc::new(AtomicBool::new(false)),
            }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(AgyError::new(
                "UI_THREAD_TIMEOUT",
                "STA message loop did not start.",
            )),
        }
    }

    /// Convenience constructor backed by `NoopVisionHooks` (useful for headless/unit testing).
    pub fn new_with_noop() -> AgyResult<Self> {
        Self::new(Arc::new(NoopVisionHooks::new()))
    }

    pub fn hooks(&self) -> &Arc<dyn VisionHooks> {
        &self.hooks
    }

    /// Dispatches a native desktop command (`windows`, `observe`, `find`, `read`, `query`,
    /// `act`, `capture`, `system`, `session`, `batch`, `lease`, `presentation`, `ocr`) using
    /// the service's configured `VisionHooks`.
    pub fn dispatch(&self, method: &str, args: &Value) -> AgyResult<Value> {
        self.dispatch_with_hooks(method, args, self.hooks.as_ref())
    }

    /// Dispatches a native desktop command using an explicit per-call `&dyn VisionHooks`
    /// without any unsafe lifetime transmutation.
    pub fn dispatch_with_hooks(
        &self,
        method: &str,
        args: &Value,
        hooks: &dyn VisionHooks,
    ) -> AgyResult<Value> {
        if self.poisoned.load(Ordering::Acquire) {
            return Err(AgyError::new(
                "UI_THREAD_CLOSED",
                "STA worker was recycled after a target UI timeout.",
            ));
        }

        let tx_guard = self.dispatch_gate.lock().map_err(|_| {
            AgyError::new("UI_THREAD_CLOSED", "WinCoreService dispatch lock poisoned.")
        })?;

        let (step_tx, step_rx) = mpsc::channel::<WorkerStep>();
        let (reply_tx, reply_rx) = mpsc::channel::<HookReply>();

        let watchdog_budget_ms = args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .map(|t| (t.clamp(100, 60_000) + 6_000).max(20_000))
            .unwrap_or(20_000);
        let watchdog_timeout = Duration::from_millis(watchdog_budget_ms);

        tx_guard
            .send(StaCommand::Dispatch {
                method: method.to_string(),
                args: args.clone(),
                step_tx,
                reply_rx,
            })
            .map_err(|_| AgyError::new("UI_THREAD_CLOSED", "STA message loop has closed."))?;

        loop {
            let step = match step_rx.recv_timeout(watchdog_timeout) {
                Ok(s) => s,
                Err(RecvTimeoutError::Timeout) => {
                    self.poisoned.store(true, Ordering::Release);
                    return Err(AgyError::new(
                        "UI_THREAD_CLOSED",
                        "Target application stopped responding to UIA within timeout; STA worker recycled.",
                    ));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(AgyError::new(
                        "UI_THREAD_CLOSED",
                        "STA worker exited unexpectedly.",
                    ));
                }
            };
            match step {
                WorkerStep::CallHook(call) => {
                    let reply = match call {
                        HookCall::CaptureWindow {
                            hwnd,
                            window_id,
                            params,
                        } => {
                            HookReply::ValueResult(hooks.capture_window(hwnd, &window_id, &params))
                        }
                        HookCall::CaptureDisplay { display_id, params } => {
                            HookReply::ValueResult(hooks.capture_display(&display_id, &params))
                        }
                        HookCall::OcrPng {
                            png_bytes,
                            language,
                            timeout_ms,
                        } => HookReply::ValueResult(hooks.ocr_png(
                            &png_bytes,
                            language.as_deref(),
                            timeout_ms,
                        )),
                        HookCall::OcrWindow {
                            hwnd,
                            window_id,
                            params,
                        } => HookReply::ValueResult(hooks.ocr_window(hwnd, &window_id, &params)),
                        HookCall::PresentationRequest { params } => {
                            HookReply::ValueResult(hooks.presentation_request(&params))
                        }
                        HookCall::ControlRequest { operation, params } => {
                            HookReply::ValueResult(hooks.control_request(&operation, &params))
                        }
                        HookCall::IsUserStopped => HookReply::Bool(hooks.is_user_stopped()),
                        HookCall::ClearUserStopped => {
                            hooks.clear_user_stopped();
                            HookReply::Unit
                        }
                        HookCall::OwnsOverlayWindow { hwnd } => {
                            HookReply::Bool(hooks.owns_overlay_window(hwnd))
                        }
                    };
                    if reply_tx.send(reply).is_err() {
                        break;
                    }
                }
                WorkerStep::Finished(res) => return res,
            }
        }
        Err(AgyError::new(
            "UI_THREAD_CLOSED",
            "STA worker closed during hook execution.",
        ))
    }
}

impl HostBridge for WinCoreService {
    fn request(&self, method: &str, params: &Value) -> Result<Value, AgyError> {
        self.dispatch(method, params)
    }

    fn is_user_stopped(&self) -> bool {
        self.hooks.is_user_stopped()
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }
}

impl Drop for WinCoreService {
    fn drop(&mut self) {
        if self.poisoned.load(Ordering::Acquire) {
            // Do not block shutdown waiting for an abandoned STA thread stuck inside a hung app.
            if let Ok(mut worker_opt) = self.worker.lock() {
                let _ = worker_opt.take();
            }
            return;
        }
        if let Ok(tx) = self.dispatch_gate.lock() {
            let _ = tx.send(StaCommand::Shutdown);
        }
        if let Ok(mut worker_opt) = self.worker.lock() {
            if let Some(handle) = worker_opt.take() {
                let start = Instant::now();
                while !handle.is_finished() && start.elapsed() < Duration::from_millis(1500) {
                    thread::sleep(Duration::from_millis(15));
                }
                if handle.is_finished() {
                    let _ = handle.join();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poisoned_sta_service_fails_fast_and_drops_without_blocking() {
        let hooks: Arc<dyn VisionHooks> = Arc::new(NoopVisionHooks::new());
        let svc = WinCoreService::new_for_current_desktop_testing(hooks).unwrap();
        svc.poisoned.store(true, Ordering::Release);
        let err = svc.dispatch("windows", &json!({})).unwrap_err();
        assert_eq!(err.code, "UI_THREAD_CLOSED");
        let start = Instant::now();
        drop(svc);
        assert!(start.elapsed() < Duration::from_millis(250));
    }
}
