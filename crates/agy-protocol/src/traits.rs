use crate::error::{AgyError, AgyResult};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Decoupling interface implemented by `agy-win-vision` (`VisionEngine`) and consumed by
/// `agy-win-core` (`WinCoreService`) and `agy-server` (`DesktopController`).
pub trait VisionHooks: Send + Sync {
    /// Captures a window in RAM (`mode: "window"` via `Windows.Graphics.Capture` / `PrintWindow`
    /// or `mode: "screen"` via visible screen pixels), optionally fusing UIA + OCR Set-of-Marks
    /// badges (`annotate: true`, `include_ocr: true`) and storing a 10s single-use `capture_id`.
    fn capture_window(&self, hwnd: isize, window_id: &str, params: &Value) -> AgyResult<Value>;

    /// Captures a display monitor in RAM (`display_id` from `list_displays`), storing a 10s
    /// single-use `capture_id`.
    fn capture_display(&self, display_id: &str, params: &Value) -> AgyResult<Value>;

    /// Runs zero-token in-RAM Local Windows OCR (`Windows.Media.Ocr`) on raw PNG bytes.
    fn ocr_png(
        &self,
        png_bytes: &[u8],
        language: Option<&str>,
        timeout_ms: u32,
    ) -> AgyResult<Value>;

    /// Captures a window (or sub-region) in RAM and runs Local Windows OCR, returning text,
    /// line/word marks, and a 10s `capture_id` usable with `click_mark` or `click_ocr`.
    fn ocr_window(&self, hwnd: isize, window_id: &str, params: &Value) -> AgyResult<Value>;

    /// Handles visual overlay / cursor presentation requests (`begin`, `end`, `cue`,
    /// `tab_visibility`, `promote_window`, desktop `glide`/`highlight`/`banner`, `owns_window`).
    fn presentation_request(&self, params: &Value) -> AgyResult<Value>;

    /// Handles control scope & cursor lifecycle operations (`control_status`, `control_start`,
    /// `control_end`, `control_stop`, `control_resume`, `cursor_config`, `cursor_status`,
    /// `cursor_remove`, `capabilities`, and `resolve_capture` for `capture_id` lookups).
    fn control_request(&self, operation: &str, params: &Value) -> AgyResult<Value>;

    /// Returns true if the user pressed `ESC` or took over the physical mouse during active desktop input.
    fn is_user_stopped(&self) -> bool;

    /// Clears the `USER_STOPPED` latch upon explicit `control_resume`.
    fn clear_user_stopped(&self);

    /// Optional helper checking whether `hwnd` belongs to an active visual overlay window
    /// so window enumeration (`desktop_windows` / `list_apps`) excludes overlay surfaces.
    fn owns_overlay_window(&self, hwnd: isize) -> bool {
        self.presentation_request(&json!({
            "operation": "owns_window",
            "hwnd": hwnd
        }))
        .ok()
        .and_then(|v| v.get("owned").and_then(Value::as_bool))
        .unwrap_or(false)
    }
}

/// Decoupling interface consumed by `agy-browser` (`BrowserController`) and `agy-quickjs`
/// (`WorkflowRuntime`) to talk to the native desktop/vision host without circular crate dependencies.
pub trait HostBridge: Send + Sync {
    fn request(&self, method: &str, params: &Value) -> Result<Value, AgyError>;
    fn is_user_stopped(&self) -> bool;
    fn generation(&self) -> u64;
}

/// No-op `VisionHooks` implementation for isolated unit tests.
#[derive(Debug, Default)]
pub struct NoopVisionHooks {
    stopped: AtomicBool,
}

impl NoopVisionHooks {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_user_stopped(&self, stopped: bool) {
        self.stopped.store(stopped, Ordering::SeqCst);
    }
}

impl VisionHooks for NoopVisionHooks {
    fn capture_window(&self, _hwnd: isize, window_id: &str, _params: &Value) -> AgyResult<Value> {
        Ok(json!({
            "capture_id": "c-noop-1",
            "window_id": window_id,
            "mode": "window",
            "width": 1,
            "height": 1,
            "expires_in_ms": 10000
        }))
    }

    fn capture_display(&self, display_id: &str, _params: &Value) -> AgyResult<Value> {
        Ok(json!({
            "capture_id": "c-noop-display-1",
            "display_id": display_id,
            "mode": "display",
            "width": 1,
            "height": 1,
            "expires_in_ms": 10000
        }))
    }

    fn ocr_png(
        &self,
        _png_bytes: &[u8],
        language: Option<&str>,
        _timeout_ms: u32,
    ) -> AgyResult<Value> {
        Ok(json!({
            "text": "",
            "language": language.unwrap_or("en-US"),
            "available_languages": [],
            "scale": 1.0,
            "line_count": 0,
            "word_count": 0,
            "elapsed_ms": 0,
            "phrases": []
        }))
    }

    fn ocr_window(&self, _hwnd: isize, window_id: &str, _params: &Value) -> AgyResult<Value> {
        Ok(json!({
            "text": "",
            "complete": true,
            "source": "windows_ocr",
            "mode": "window",
            "window_id": window_id,
            "capture_id": "c-noop-ocr-1",
            "expires_in_ms": 10000,
            "marks": [],
            "image_count": 0
        }))
    }

    fn presentation_request(&self, _params: &Value) -> AgyResult<Value> {
        Ok(json!({ "ok": true, "token": "noop-lease", "owned": false }))
    }

    fn control_request(&self, operation: &str, _params: &Value) -> AgyResult<Value> {
        match operation {
            "control_stop" => {
                self.stopped.store(true, Ordering::SeqCst);
            }
            "control_resume" => {
                self.clear_user_stopped();
            }
            "control_start" if self.is_user_stopped() => {
                return Err(AgyError::user_stopped(
                    "Escape stopped control. Resume only after a new explicit user instruction.",
                ));
            }
            _ => {}
        }
        Ok(json!({
            "armed": !self.is_user_stopped(),
            "paused": self.is_user_stopped(),
            "active": false
        }))
    }

    fn is_user_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    fn clear_user_stopped(&self) {
        self.stopped.store(false, Ordering::SeqCst);
    }
}

/// No-op `HostBridge` implementation for isolated unit tests.
#[derive(Debug)]
pub struct NoopHostBridge {
    stopped: AtomicBool,
    generation: AtomicU64,
}

impl Default for NoopHostBridge {
    fn default() -> Self {
        Self {
            stopped: AtomicBool::new(false),
            generation: AtomicU64::new(1),
        }
    }
}

impl NoopHostBridge {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_user_stopped(&self, stopped: bool) {
        self.stopped.store(stopped, Ordering::SeqCst);
    }

    pub fn bump_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }
}

impl HostBridge for NoopHostBridge {
    fn request(&self, _method: &str, _params: &Value) -> Result<Value, AgyError> {
        if self.is_user_stopped() {
            return Err(AgyError::user_stopped(
                "Escape stopped control. Resume only after a new explicit user instruction.",
            ));
        }
        Ok(json!({ "armed": true, "token": "noop-token" }))
    }

    fn is_user_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }
}
