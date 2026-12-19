pub mod canvas;
pub mod capture;
pub mod hooks;
pub mod ocr;
pub mod overlay;
pub mod trajectory;
pub mod types;

pub use agy_protocol::{AgyError, AgyResult, VisionHooks};
pub use canvas::{
    build_pointer_aura, paint_highlight_box, paint_pointer_frame, paint_screen_frame,
    paint_status_banner, render_synthetic_text_bitmap, render_synthetic_text_png, LayeredSurface,
    PremultipliedBgraCanvas, RawBitmap, AURA_ORIGIN, AURA_SIDE, CUE_DURATION_MS, HIGHLIGHT_PAD,
    POINTER_INSET, POINTER_SIDE,
};
pub use capture::{
    capture_print_window, capture_screen_bitblt, capture_window_region_in_ram,
    capture_window_wgc_or_printwindow, dispose_shared_d3d11, fuse_and_annotate_som,
    warm_wgc_slot_count, wgc_is_supported, CaptureRecord, CaptureStore, MarkEntry, UiaMarkInput,
    CAPTURE_TTL, MAX_CAPTURE_PIXELS, MAX_STORED_CAPTURES,
};
pub use hooks::{
    control_scope_suffix, ensure_interactive_desktop, is_interactive_desktop, InputLease,
    SafetyController, ARMED_AUTO_EXPIRE_MS, FADE_OUT_MS, FLOW_HOLD_MS, IDLE_HIDE_MS, INPUT_TAG,
};
pub use ocr::{
    available_ocr_languages, format_browser_ocr_json, match_ocr_targets, recognize_bitmap,
    recognize_png_bytes, resolve_ocr_engine, to_software_bitmap, OcrPhraseHit, OcrScanResult,
    OcrTargetMatch, OcrWordHit,
};
pub use overlay::{CursorProfile, OverlayController, OverlayHwndTable};
pub use trajectory::{
    compute_glide_duration_ms, minimum_jerk_scalar, CustomCursorMotion, MinimumJerkTrajectory,
    TrajectorySample,
};
pub use types::{
    enumerate_displays, extended_frame_bounds, foreground_owns, foreground_window,
    get_display_metrics_for_point, get_display_metrics_for_rect, hwnd_from_isize, hwnd_to_isize,
    is_valid_window, is_window_cleanly_visible_on_screen, is_window_cloaked, is_window_minimized,
    is_window_visible, physical_cursor_pos, primary_display_bounds, root_window_from_point,
    set_physical_cursor_pos, trim_ellipsis, virtual_screen_bounds, window_class_name, window_pid,
    window_rect, window_title, ColorArgb, DisplayInfo, DisplayMetrics, PointF, PointI, PointerCue,
    PresentationTheme, RectI,
};

use capture::{execute_capture_display, execute_capture_window, execute_ocr_window};
use serde_json::{json, Value};
use std::sync::Arc;
use types::{json_bool, json_i32, json_str};

/// Unified pure-Rust Direct3D11 + `Windows.Graphics.Capture` engine, zero-token in-RAM
/// `Windows.Media.Ocr` scanner, Hybrid UIA+OCR Set-of-Marks annotator, low-level `ESC` &
/// physical mouse takeover safety hooks, and 180–240Hz `UpdateLayeredWindow` visual overlay system.
pub struct VisionEngine {
    captures: CaptureStore,
    overlay: OverlayController,
}

impl Default for VisionEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl VisionEngine {
    pub fn new() -> Self {
        Self {
            captures: CaptureStore::new(),
            overlay: OverlayController::new(),
        }
    }

    /// Initializes the engine with `USER_STOPPED` pre-latched (matching `--control-paused` CLI boot).
    pub fn with_preserved_stop() -> Self {
        SafetyController::global().preserve_stop();
        Self::new()
    }

    #[inline]
    pub fn captures(&self) -> &CaptureStore {
        &self.captures
    }

    #[inline]
    pub fn overlay(&self) -> &OverlayController {
        &self.overlay
    }

    #[inline]
    pub fn safety(&self) -> &'static Arc<SafetyController> {
        SafetyController::global()
    }

    /// Subscribes a callback invoked asynchronously the first time `ESC` or physical mouse takeover stops control.
    pub fn on_control_stopped(&self, callback: impl Fn(&str) + Send + Sync + 'static) {
        SafetyController::global().add_stop_listener(Arc::new(callback));
    }

    ///Interruptible delay checking `USER_STOPPED` throughout `milliseconds`.
    pub fn delay(&self, milliseconds: u32) -> AgyResult<()> {
        SafetyController::global().delay(milliseconds)
    }

    /// Throws `USER_STOPPED` (`AgyError`) if Escape or physical mouse takeover is latched.
    pub fn check_not_stopped(&self) -> AgyResult<()> {
        SafetyController::global().check()
    }

    /// Refreshes the 60s Escape-armed activity timer while a control task is active.
    pub fn touch_armed(&self) {
        SafetyController::global().touch_armed();
    }

    pub fn shutdown(&self) {
        self.overlay.shutdown();
        SafetyController::global().stop_hook_thread();
        dispose_shared_d3d11();
    }

    fn resolve_capture_request(&self, params: &Value) -> AgyResult<Value> {
        let capture_id = json_str(params, "capture_id", 120)?
            .ok_or_else(|| AgyError::invalid_argument("capture_id is required."))?;
        let window_id = json_str(params, "window_id", 120)?.unwrap_or("");
        let hwnd_raw = params.get("hwnd").and_then(Value::as_i64).unwrap_or(0) as isize;
        let consume = json_bool(params, "consume", false)?;
        let require_fg = json_bool(params, "require_foreground", true)?;

        // Mode 1: Set-of-Marks `mark` resolution (`click_mark`)
        if params.get("mark").is_some() {
            let mark_num = json_i32(params, "mark", -1, 1, 200)? as u32;
            let (entry, baseline) = self
                .captures
                .resolve_mark(capture_id, window_id, hwnd_raw, mark_num, consume)?;
            return Ok(json!({
                "mark": entry.mark,
                "screen_x": entry.screen_x,
                "screen_y": entry.screen_y,
                "screen_bounds": {
                    "left": entry.screen_bounds.left,
                    "top": entry.screen_bounds.top,
                    "right": entry.screen_bounds.right,
                    "bottom": entry.screen_bounds.bottom
                },
                "window_bounds": {
                    "left": baseline.left,
                    "top": baseline.top,
                    "right": baseline.right,
                    "bottom": baseline.bottom
                },
                "ref": entry.reference,
                "role": entry.role,
                "name": entry.name
            }));
        }

        // Mode 2: Cached OCR target resolution (`click_ocr` with `capture_id`)
        if let Some(query) = json_str(params, "query", 10000)? {
            let rec = self.captures.get_fresh(capture_id).ok_or_else(|| {
                AgyError::new(
                    "STALE_CAPTURE",
                    "OCR capture_id is missing, expired, consumed, or has no OCR scan.",
                )
            })?;
            if rec
                .window_id
                .as_deref()
                .is_some_and(|w| !window_id.is_empty() && w != window_id)
            {
                return Err(AgyError::new(
                    "STALE_CAPTURE",
                    "OCR capture_id is missing, expired, consumed, or has no OCR scan.",
                ));
            }
            let Some(scan) = rec.ocr_scan.as_ref() else {
                return Err(AgyError::new(
                    "STALE_CAPTURE",
                    "OCR capture_id is missing, expired, consumed, or has no OCR scan.",
                ));
            };
            let baseline = rec.window_rect.unwrap_or(rec.source_rect);
            if hwnd_raw != 0 {
                let live = window_rect(hwnd_from_isize(hwnd_raw)).ok_or_else(|| {
                    AgyError::new("WINDOW_CHANGED", "Window geometry is unavailable.")
                })?;
                if rec.window_rect.is_some_and(|orig| orig != live) {
                    return Err(AgyError::new(
                        "WINDOW_CHANGED",
                        "Window moved or resized after OCR read. Read OCR again.",
                    ));
                }
            }
            let exact = json_bool(params, "exact", true)?;
            let matches = match_ocr_targets(scan, query, exact);
            let candidates: Vec<Value> = scan
                .phrases
                .iter()
                .take(10)
                .map(|p| {
                    json!({
                        "text": trim_ellipsis(&p.text, 120),
                        "bounds": {
                            "x": p.screen_bounds.left - baseline.left,
                            "y": p.screen_bounds.top - baseline.top,
                            "width": p.screen_bounds.width(),
                            "height": p.screen_bounds.height()
                        }
                    })
                })
                .collect();
            if consume && !matches.is_empty() {
                let _ = self.captures.consume(capture_id);
            }
            return Ok(json!({
                "language": scan.language,
                "window_bounds": {
                    "left": baseline.left,
                    "top": baseline.top,
                    "right": baseline.right,
                    "bottom": baseline.bottom
                },
                "matches": matches.into_iter().map(|m| json!({
                    "index": m.index,
                    "text": m.text,
                    "screen_x": m.screen_x,
                    "screen_y": m.screen_y,
                    "screen_bounds": {
                        "left": m.screen_bounds.left,
                        "top": m.screen_bounds.top,
                        "right": m.screen_bounds.right,
                        "bottom": m.screen_bounds.bottom
                    },
                    "bounds": {
                        "x": m.screen_bounds.left - baseline.left,
                        "y": m.screen_bounds.top - baseline.top,
                        "width": m.screen_bounds.width(),
                        "height": m.screen_bounds.height()
                    }
                })).collect::<Vec<_>>(),
                "candidates": candidates
            }));
        }

        // Mode 3: Image `(x, y)` coordinate mapping (`click_point`, `mouse_move`, `mouse_wheel`, `drag_point`)
        if params.get("x").is_some() && params.get("y").is_some() {
            let x = json_i32(params, "x", -1, 0, 1599)?;
            let y = json_i32(params, "y", -1, 0, 1599)?;
            let pt = self.captures.map_capture_point(
                capture_id,
                window_id,
                hwnd_raw,
                x,
                y,
                require_fg,
                consume,
                |h| self.overlay.owns_window(h),
            )?;
            return Ok(json!({
                "screen_x": pt.x,
                "screen_y": pt.y
            }));
        }

        // Mode 4: Metadata inspection (`get_capture`)
        let rec = self.captures.get_fresh(capture_id).ok_or_else(|| {
            AgyError::new(
                "STALE_CAPTURE",
                "Capture is missing, expired, used, or belongs to another window. Capture again.",
            )
        })?;
        Ok(json!({
            "capture_id": rec.id,
            "window_id": rec.window_id,
            "display_id": rec.display_id,
            "image_width": rec.image_width,
            "image_height": rec.image_height,
            "source_rect": {
                "left": rec.source_rect.left,
                "top": rec.source_rect.top,
                "right": rec.source_rect.right,
                "bottom": rec.source_rect.bottom
            },
            "window_rect": rec.window_rect.map(|r| json!({
                "left": r.left,
                "top": r.top,
                "right": r.right,
                "bottom": r.bottom
            })),
            "mark_count": rec.marks.len(),
            "has_ocr": rec.ocr_scan.is_some()
        }))
    }
}

impl VisionHooks for VisionEngine {
    fn capture_window(&self, hwnd: isize, window_id: &str, params: &Value) -> AgyResult<Value> {
        SafetyController::global().touch_armed();
        execute_capture_window(&self.captures, hwnd, window_id, params, |h| {
            self.overlay.owns_window(h)
        })
    }

    fn capture_display(&self, display_id: &str, params: &Value) -> AgyResult<Value> {
        SafetyController::global().touch_armed();
        execute_capture_display(&self.captures, display_id, params)
    }

    fn ocr_png(
        &self,
        png_bytes: &[u8],
        language: Option<&str>,
        timeout_ms: u32,
    ) -> AgyResult<Value> {
        let scan = recognize_png_bytes(png_bytes, language, timeout_ms.clamp(200, 8000))?;
        Ok(format_browser_ocr_json(&scan))
    }

    fn ocr_window(&self, hwnd: isize, window_id: &str, params: &Value) -> AgyResult<Value> {
        SafetyController::global().touch_armed();
        execute_ocr_window(&self.captures, hwnd, window_id, params, |h| {
            self.overlay.owns_window(h)
        })
    }

    fn presentation_request(&self, params: &Value) -> AgyResult<Value> {
        self.overlay.presentation_request(params)
    }

    fn control_request(&self, operation: &str, params: &Value) -> AgyResult<Value> {
        match operation {
            "capabilities" => {
                let langs = available_ocr_languages();
                Ok(json!({
                    "window_capture": wgc_is_supported(),
                    "screen_capture": true,
                    "ocr_available": !langs.is_empty(),
                    "ocr_languages": langs,
                    "interactive_desktop": is_interactive_desktop()
                }))
            }
            "resolve_capture" | "get_capture" => self.resolve_capture_request(params),
            "consume_capture" => {
                let id = json_str(params, "capture_id", 120)?
                    .ok_or_else(|| AgyError::invalid_argument("capture_id is required."))?;
                let consumed = self.captures.consume(id).is_some();
                Ok(json!({ "consumed": consumed }))
            }
            "check_stopped" => {
                self.check_not_stopped()?;
                Ok(json!({ "paused": false }))
            }
            "delay" => {
                let ms = json_i32(params, "ms", 0, 0, 60_000)? as u32;
                self.delay(ms)?;
                Ok(json!({ "ok": true }))
            }
            "touch_armed" => {
                self.touch_armed();
                Ok(json!({ "ok": true }))
            }
            _ => self.overlay.control_operation(operation, params),
        }
    }

    fn is_user_stopped(&self) -> bool {
        SafetyController::global().is_paused()
    }

    fn clear_user_stopped(&self) {
        SafetyController::global().resume();
    }

    fn owns_overlay_window(&self, hwnd: isize) -> bool {
        self.overlay.owns_window(hwnd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agy_protocol::decode_png;
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    #[test]
    fn minimum_jerk_trajectory_endpoints_c2_continuity_and_fitts_duration() {
        // 1. Scalar 10t^3 - 15t^4 + 6t^5 polynomial verification
        assert!((minimum_jerk_scalar(0.0) - 0.0).abs() < 1e-12);
        assert!((minimum_jerk_scalar(0.5) - 0.5).abs() < 1e-12);
        assert!((minimum_jerk_scalar(1.0) - 1.0).abs() < 1e-12);

        let mut prev = 0.0;
        for step in 1..=100 {
            let v = minimum_jerk_scalar((step as f64) / 100.0);
            assert!(v > prev, "minimum_jerk_scalar must be strictly increasing");
            prev = v;
        }

        // 2. Duration bounds: desktop 38..=120ms, browser virtual 28..=95ms
        let d_short_desk = compute_glide_duration_ms(5.0, 28.0, 1.0, false);
        let d_long_desk = compute_glide_duration_ms(4000.0, 16.0, 1.0, false);
        assert!((38.0..=120.0).contains(&d_short_desk));
        assert!((38.0..=120.0).contains(&d_long_desk));
        assert!(d_long_desk > d_short_desk);

        let d_short_virt = compute_glide_duration_ms(5.0, 28.0, 1.0, true);
        let d_long_virt = compute_glide_duration_ms(4000.0, 16.0, 1.0, true);
        assert!((28.0..=95.0).contains(&d_short_virt));
        assert!((28.0..=95.0).contains(&d_long_virt));
        assert!(d_long_virt < d_long_desk);

        // 3. 2D Minimum-Jerk + lateral bow + mid-flight C2 retargeting + closeEnough arrival
        let mut traj = MinimumJerkTrajectory::new(PointF::new(100.0, 200.0));
        let dur_ms = traj.retarget(PointF::new(700.0, 200.0), 1000.0, false, 28.0, 1.0, false);
        assert!((38..=120).contains(&dur_ms));
        let close_ms = traj.close_enough_wait_ms();
        assert!(close_ms < dur_ms && close_ms > 0);
        assert!(minimum_jerk_scalar(0.80) > 0.94);

        let s0 = traj.sample(1000.0);
        assert!((s0.position.x - 100.0).abs() < 1e-4);
        assert!((s0.position.y - 200.0).abs() < 1e-4);
        assert!(s0.velocity.x.abs() < 1e-4 && s0.velocity.y.abs() < 1e-4);

        // Midpoint has lateral arc bow (`y != 200.0`) because horizontal distance 600 > 24px
        let mid_time = 1000.0 + traj.duration_ms * 0.5;
        let smid = traj.sample(mid_time);
        assert!((smid.position.x - 400.0).abs() < 1.0);
        assert!(
            (smid.position.y - 200.0).abs() > 2.0,
            "expected non-zero lateral arc bow at midpoint, got y={}",
            smid.position.y
        );
        assert!(smid.velocity.x > 1.0);

        // Retarget mid-flight at t = 0.4 preserves exact C0 position without jump
        let retarget_t = 1000.0 + traj.duration_ms * 0.4;
        let before_retarget = traj.sample(retarget_t);
        let dur2 = traj.retarget(
            PointF::new(500.0, 600.0),
            retarget_t,
            false,
            32.0,
            1.0,
            false,
        );
        assert!(dur2 >= 38);
        let after_retarget = traj.sample(retarget_t);
        assert!((before_retarget.position.x - after_retarget.position.x).abs() < 1e-3);
        assert!((before_retarget.position.y - after_retarget.position.y).abs() < 1e-3);

        // Arrives cleanly at exact target with zero velocity & zero acceleration
        let end_sample = traj.sample(retarget_t + traj.duration_ms + 1.0);
        assert_eq!(end_sample.position, PointF::new(500.0, 600.0));
        assert_eq!(end_sample.velocity, PointF::new(0.0, 0.0));
        assert_eq!(end_sample.accel, PointF::new(0.0, 0.0));
    }

    #[test]
    fn premultiplied_bgra32_renderers_uphold_alpha_invariants_and_viewport_clipping() {
        // 1. Highlight box: azure border (A > 180, B > R) and transparent interior (A == 0)
        let hl = paint_highlight_box(120, 40, 1.0);
        assert!(hl.verify_premultiplied_invariant());
        let border_px = hl.pixel_at(HIGHLIGHT_PAD as u32, (HIGHLIGHT_PAD + 20) as u32);
        let center_px = hl.pixel_at(hl.width / 2, hl.height / 2);
        assert!(
            border_px[3] > 180 && border_px[0] > border_px[2],
            "expected azure high-alpha border, got BGRA={border_px:?}"
        );
        assert_eq!(
            center_px[3], 0,
            "highlight interior must be 100% transparent"
        );

        // 2. Ambient screen frame: border lit (`edge_inset = 1.5` -> peak outer rim at `x = 1`), screen center completely transparent
        let mut frame = PremultipliedBgraCanvas::new(800, 600);
        paint_screen_frame(
            &mut frame,
            PointI::new(0, 0),
            &[(RectI::from_xywh(0, 0, 800, 600), 1.0)],
        );
        assert!(frame.verify_premultiplied_invariant());
        let rim_px = frame.pixel_at(1, 300);
        let glow_px = frame.pixel_at(8, 300);
        let mid_px = frame.pixel_at(400, 300);
        assert!(
            rim_px[3] >= 240 && rim_px[0] > rim_px[2],
            "expected crisp outer azure rim at x=1, got {rim_px:?}"
        );
        assert!(
            glow_px[3] > 60 && glow_px[0] > glow_px[2],
            "expected inner atmospheric azure glow at x=8, got {glow_px:?}"
        );
        assert_eq!(mid_px, [0, 0, 0, 0]);

        // 3. Status banner DPI scaling (1x vs 2x) + Vietnamese Unicode rendering
        let mut b1 = PremultipliedBgraCanvas::new(720, 96);
        let r1 = paint_status_banner(&mut b1, None, 1.0);
        assert!(b1.verify_premultiplied_invariant());
        assert!(r1.width() >= 300 && r1.height() == 34);
        let pill_center = b1.pixel_at((r1.left + r1.width() / 2) as u32, (r1.top + 4) as u32);
        assert!(pill_center[3] > 200);

        let mut b2 = PremultipliedBgraCanvas::new(1440, 192);
        let r2 = paint_status_banner(&mut b2, Some("Đang thao tác · ESC để dừng"), 2.0);
        assert!(b2.verify_premultiplied_invariant());
        assert_eq!(r2.height(), 68);
        assert!(r2.width() >= 600);

        // 4. Pointer 112x112 + aura + arrow + cues + strict Browser viewport clipping
        let aura = build_pointer_aura(1.0);
        assert!(aura.verify_premultiplied_invariant());
        let mut ptr = PremultipliedBgraCanvas::new(POINTER_SIDE, POINTER_SIDE);
        let clip_rect = RectI::from_ltrb(30, 30, 80, 80);
        for cue in [
            PointerCue::Click,
            PointerCue::TypeKey,
            PointerCue::ScrollDown,
            PointerCue::ScrollRight,
        ] {
            paint_pointer_frame(
                &mut ptr,
                &aura,
                (0.35, -0.25),
                1.0,
                true,
                cue,
                Some(120.0),
                Some(clip_rect),
            );
            assert!(ptr.verify_premultiplied_invariant());
            // Verify zero pixels leaked outside `clip_rect`
            for y in 0..POINTER_SIDE {
                for x in 0..POINTER_SIDE {
                    if !clip_rect.contains_point(x as i32, y as i32) {
                        assert_eq!(
                            ptr.pixel_at(x, y),
                            [0, 0, 0, 0],
                            "pixel ({x},{y}) leaked outside browser viewport clip"
                        );
                    }
                }
            }
        }

        // 5. Win32 LayeredSurface DIB allocation & upload
        let mut surface = LayeredSurface::new(POINTER_SIDE, POINTER_SIDE)
            .expect("Win32 DIB LayeredSurface should allocate cleanly");
        surface.upload(&ptr).expect("upload should succeed");
    }

    #[test]
    fn capture_store_single_use_expiry_ring_eviction_and_hybrid_som_fusion() {
        let store = CaptureStore::new();

        // 1. Insert capture with marks & verify single-use consumption
        let cid = store.next_capture_id();
        assert!(cid.starts_with("c-"));
        store.insert(CaptureRecord {
            id: cid.clone(),
            window_id: Some("w-1".to_string()),
            hwnd: None,
            window_rect: Some(RectI::from_xywh(100, 200, 800, 600)),
            source_rect: RectI::from_xywh(100, 200, 800, 600),
            image_width: 400,
            image_height: 300,
            created_at: Instant::now(),
            display_id: None,
            display_bounds: None,
            window_baselines: HashMap::new(),
            hwnd_baselines: HashMap::new(),
            marks: vec![MarkEntry {
                mark: 1,
                screen_x: 200,
                screen_y: 300,
                screen_bounds: RectI::from_xywh(160, 280, 80, 40),
                reference: "@e:1".to_string(),
                role: "button".to_string(),
                name: "Save".to_string(),
            }],
            ocr_scan: None,
        });

        // Wrong window_id rejected without consuming
        let wrong_win = store
            .map_capture_point(&cid, "w-other", 0, 50, 50, false, true, |_| false)
            .unwrap_err();
        assert_eq!(wrong_win.code, "STALE_CAPTURE");

        // Out-of-bounds image coordinates rejected without consuming
        let oob = store
            .map_capture_point(&cid, "w-1", 0, 400, 10, false, true, |_| false)
            .unwrap_err();
        assert_eq!(oob.code, "INVALID_ARGUMENT");

        // Non-consuming lookup succeeds (`400x300` -> `800x600` = 2x scale)
        let pt = store
            .map_capture_point(&cid, "w-1", 0, 50, 50, false, false, |_| false)
            .unwrap();
        assert_eq!(pt, PointI::new(100 + 101, 200 + 101));

        // Consuming lookup succeeds once, then rejects subsequent reuse as `STALE_CAPTURE`
        let (mark, _) = store.resolve_mark(&cid, "w-1", 0, 1, true).unwrap();
        assert_eq!(mark.name, "Save");
        let reused = store.resolve_mark(&cid, "w-1", 0, 1, false).unwrap_err();
        assert_eq!(reused.code, "STALE_CAPTURE");

        // 2. Expired (>10s) token is rejected as `STALE_CAPTURE`
        let expired_id = store.next_capture_id();
        store.insert(CaptureRecord {
            id: expired_id.clone(),
            window_id: Some("w-1".to_string()),
            hwnd: None,
            window_rect: Some(RectI::from_xywh(0, 0, 200, 200)),
            source_rect: RectI::from_xywh(0, 0, 200, 200),
            image_width: 200,
            image_height: 200,
            created_at: Instant::now() - Duration::from_secs(11),
            display_id: None,
            display_bounds: None,
            window_baselines: HashMap::new(),
            hwnd_baselines: HashMap::new(),
            marks: Vec::new(),
            ocr_scan: None,
        });
        assert!(store.get_fresh(&expired_id).is_none());
        let exp_err = store
            .map_capture_point(&expired_id, "w-1", 0, 10, 10, false, true, |_| false)
            .unwrap_err();
        assert_eq!(exp_err.code, "STALE_CAPTURE");

        // 3. Ring capacity cap (MAX_STORED_CAPTURES = 8) evicts oldest
        let mut ids = Vec::new();
        for _ in 0..10 {
            let id = store.next_capture_id();
            ids.push(id.clone());
            store.insert(CaptureRecord {
                id,
                window_id: Some("w-1".to_string()),
                hwnd: None,
                window_rect: Some(RectI::from_xywh(0, 0, 100, 100)),
                source_rect: RectI::from_xywh(0, 0, 100, 100),
                image_width: 100,
                image_height: 100,
                created_at: Instant::now(),
                display_id: None,
                display_bounds: None,
                window_baselines: HashMap::new(),
                hwnd_baselines: HashMap::new(),
                marks: Vec::new(),
                ocr_scan: None,
            });
        }
        assert!(store.get_fresh(&ids[0]).is_none());
        assert!(store.get_fresh(&ids[1]).is_none());
        assert!(store.get_fresh(&ids[9]).is_some());

        // 4. Hybrid UIA + OCR Set-of-Marks 35% IoU overlap deduplication & pixel check
        let white_png = RawBitmap::new_solid(240, 140, ColorArgb::rgb(255, 255, 255))
            .unwrap()
            .to_png_bytes()
            .unwrap();
        let src_rect = RectI::from_xywh(100, 100, 240, 140);
        let uia_ctrls = vec![UiaMarkInput {
            reference: "@btn:1".to_string(),
            role: "button".to_string(),
            name: "Submit".to_string(),
            hint: None,
            screen_bounds: RectI::from_xywh(120, 140, 80, 30),
        }];
        let fake_ocr = OcrScanResult {
            text: "Submit  Canvas Action".to_string(),
            language: "en-US".to_string(),
            available_languages: vec!["en-US".to_string()],
            scale: 1.0,
            row_count: 1,
            phrases: vec![
                // Covered >35% by UIA `@btn:1` -> MUST be deduplicated
                OcrPhraseHit {
                    index: 1,
                    text: "Submit".to_string(),
                    screen_bounds: RectI::from_xywh(126, 145, 65, 20),
                    screen_x: 158,
                    screen_y: 155,
                    words: Vec::new(),
                },
                // Uncovered canvas label -> MUST become mark #2 with `source: "ocr"`
                OcrPhraseHit {
                    index: 2,
                    text: "Canvas Action".to_string(),
                    screen_bounds: RectI::from_xywh(220, 145, 100, 24),
                    screen_x: 270,
                    screen_y: 157,
                    words: Vec::new(),
                },
            ],
            words: Vec::new(),
            elapsed_ms: 12,
        };

        let (annotated_png, entries, pub_marks) = fuse_and_annotate_som(
            &white_png,
            240,
            140,
            src_rect,
            &uia_ctrls,
            Some(&fake_ocr),
            40,
        )
        .unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(pub_marks.len(), 2);
        assert_eq!(pub_marks[0]["ref"], "@btn:1");
        assert!(pub_marks[0].get("source").is_none());
        assert_eq!(pub_marks[1]["role"], "ocr_text");
        assert_eq!(pub_marks[1]["source"], "ocr");
        assert_eq!(pub_marks[1]["name"], "Canvas Action");

        let decoded = decode_png(&annotated_png).unwrap();
        let px_idx = ((40 * 240 + 20) * decoded.bpp) as usize;
        assert_eq!(
            &decoded.pixels[px_idx..px_idx + 3],
            &[49, 168, 255],
            "expected #31A8FF Set-of-Marks outline"
        );
    }

    #[test]
    fn in_ram_windows_ocr_recognizes_synthetic_png_splits_phrases_and_guards_exact_matches() {
        // 1. Deterministic Vietnamese diacritic-insensitive & exact phrase guard test
        let synthetic_scan = OcrScanResult {
            text: "Don't Save  Save\nLưu thay đổi".to_string(),
            language: "vi-VN".to_string(),
            available_languages: vec!["en-US".to_string(), "vi-VN".to_string()],
            scale: 1.0,
            row_count: 2,
            phrases: vec![
                OcrPhraseHit {
                    index: 1,
                    text: "Don't Save".to_string(),
                    screen_bounds: RectI::from_xywh(24, 82, 110, 24),
                    screen_x: 79,
                    screen_y: 94,
                    words: vec![
                        OcrWordHit {
                            text: "Don't".to_string(),
                            screen_bounds: RectI::from_xywh(24, 82, 52, 24),
                            screen_x: 50,
                            screen_y: 94,
                            phrase_index: 1,
                        },
                        OcrWordHit {
                            text: "Save".to_string(),
                            screen_bounds: RectI::from_xywh(82, 82, 52, 24),
                            screen_x: 108,
                            screen_y: 94,
                            phrase_index: 1,
                        },
                    ],
                },
                OcrPhraseHit {
                    index: 2,
                    text: "Save".to_string(),
                    screen_bounds: RectI::from_xywh(240, 82, 56, 24),
                    screen_x: 268,
                    screen_y: 94,
                    words: vec![OcrWordHit {
                        text: "Save".to_string(),
                        screen_bounds: RectI::from_xywh(240, 82, 56, 24),
                        screen_x: 268,
                        screen_y: 94,
                        phrase_index: 2,
                    }],
                },
                OcrPhraseHit {
                    index: 3,
                    text: "Luu thay doi".to_string(), // Simulated OCR tone drop
                    screen_bounds: RectI::from_xywh(24, 120, 130, 24),
                    screen_x: 89,
                    screen_y: 132,
                    words: Vec::new(),
                },
            ],
            words: Vec::new(),
            elapsed_ms: 15,
        };

        // Exact "Save" MUST NOT match "Don't Save"
        let exact_save = match_ocr_targets(&synthetic_scan, "Save", true);
        assert_eq!(exact_save.len(), 1);
        assert_eq!(exact_save[0].screen_x, 268);

        // Exact Vietnamese query with diacritics matches OCR output that dropped tone marks via folded fallback
        let vn_exact = match_ocr_targets(&synthetic_scan, "Lưu thay đổi", true);
        assert_eq!(vn_exact.len(), 1);
        assert_eq!(vn_exact[0].screen_x, 89);

        // 2. Live WinRT `Windows.Media.Ocr` in-RAM recognition on GDI-rendered synthetic PNG
        // Exercise short-lived worker thread churn (`spawn_blocking` / `--test-threads=1` regression guard)
        // to ensure `CoIncrementMTAUsage` keeps cached WinRT factories & `ENGINE_CACHE` alive across thread exits.
        let langs = std::thread::spawn(available_ocr_languages)
            .join()
            .expect("short-lived WinRT OCR probe thread should succeed");
        let langs_second_thread = std::thread::spawn(available_ocr_languages)
            .join()
            .expect("second short-lived WinRT OCR thread after first exited should not crash");
        assert_eq!(langs, langs_second_thread);
        if langs.is_empty() {
            // Machine has no Windows OCR language pack installed; verify clean OCR_UNAVAILABLE error
            let png = render_synthetic_text_png(320, 80, &[("Save", 20, 20, 18, true)]).unwrap();
            let engine = VisionEngine::new();
            let err = engine.ocr_png(&png, Some("auto"), 3000).unwrap_err();
            assert_eq!(err.code, "OCR_UNAVAILABLE");
            return;
        }

        let png_bytes = render_synthetic_text_png(
            640,
            160,
            &[
                ("File", 24, 22, 18, true),
                ("Edit", 160, 22, 18, true),
                ("View", 300, 22, 18, true),
                ("Don't Save", 24, 90, 18, true),
                ("Save", 260, 90, 18, true),
                ("Status Ready", 410, 92, 15, false),
            ],
        )
        .expect("synthetic ClearType PNG should render in RAM");

        let engine = VisionEngine::new();
        let ocr_json = engine
            .ocr_png(&png_bytes, Some("auto"), 5000)
            .expect("live in-RAM Windows.Media.Ocr should succeed");

        let full_text = ocr_json["text"].as_str().unwrap_or("");
        assert!(
            full_text.to_lowercase().contains("file") && full_text.to_lowercase().contains("save"),
            "unexpected OCR text: {full_text}"
        );
        assert!(ocr_json["word_count"].as_u64().unwrap_or(0) >= 5);
        assert!(ocr_json["line_count"].as_u64().unwrap_or(0) >= 2);

        let phrases = ocr_json["phrases"].as_array().unwrap();
        let phrase_texts: Vec<String> = phrases
            .iter()
            .filter_map(|p| p["text"].as_str().map(|s| s.to_lowercase()))
            .collect();
        assert!(
            phrase_texts.iter().any(|t| t == "file")
                && phrase_texts.iter().any(|t| t == "edit")
                && phrase_texts.iter().any(|t| t == "view"),
            "horizontal menu items should split into separate phrases, got: {phrase_texts:?}"
        );

        let raw_scan = recognize_png_bytes(&png_bytes, Some("auto"), 5000).unwrap();
        let live_exact_save = match_ocr_targets(&raw_scan, "Save", true);
        assert_eq!(
            live_exact_save.len(),
            1,
            "live exact 'Save' should match standalone Save button only, phrases={phrase_texts:?}"
        );
        assert!(
            live_exact_save[0].screen_x >= 240,
            "standalone Save x={} should be >= 240",
            live_exact_save[0].screen_x
        );
    }

    static GLOBAL_TEST_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn control_lifecycle_stop_latch_and_cursor_profile_validation() {
        let _serial = GLOBAL_TEST_GATE.lock().unwrap_or_else(|e| e.into_inner());
        let engine = VisionEngine::new();
        engine.clear_user_stopped();

        // 1. Capabilities probe
        let caps = engine.control_request("capabilities", &json!({})).unwrap();
        assert_eq!(caps["screen_capture"], true);
        assert!(caps["ocr_available"].is_boolean());

        // 2. control_stop latches USER_STOPPED and blocks control_start until control_resume
        let stopped = engine
            .control_request("control_stop", &json!({ "operation": "control_stop" }))
            .unwrap();
        assert_eq!(stopped["paused"], true);
        assert_eq!(stopped["stop_reason"], "api");
        assert!(engine.is_user_stopped());

        let blocked = engine
            .control_request("control_start", &json!({ "operation": "control_start" }))
            .unwrap_err();
        assert_eq!(blocked.code, "USER_STOPPED");

        let resumed = engine
            .control_request("control_resume", &json!({ "operation": "control_resume" }))
            .unwrap();
        assert_eq!(resumed["paused"], false);
        let resumed_obj = resumed.as_object().unwrap();
        assert!(
            !resumed_obj.contains_key("stop_reason"),
            "control_status must omit null stop_reason key (WhenWritingNull parity)"
        );
        assert!(
            !resumed_obj.contains_key("presentation"),
            "control_status must omit null presentation key before GUI overlay starts"
        );
        assert!(!engine.is_user_stopped());

        // 3. Custom cursor profile config & validation contract validation
        let bad_magenta = engine
            .control_request(
                "cursor_config",
                &json!({
                    "agent": "alpha",
                    "cursor": { "accent": "#FF00FF" }
                }),
            )
            .unwrap_err();
        assert_eq!(bad_magenta.code, "INVALID_ARGUMENT");

        let bad_range = engine
            .control_request(
                "cursor_config",
                &json!({
                    "agent": "alpha",
                    "cursor": { "travel_min_ms": 300, "travel_max_ms": 100 }
                }),
            )
            .unwrap_err();
        assert_eq!(bad_range.code, "INVALID_ARGUMENT");

        let bad_pause = engine
            .control_request(
                "cursor_config",
                &json!({
                    "agent": "alpha",
                    "cursor": { "travel_ms": 500, "pause_ms": 250 }
                }),
            )
            .unwrap_err();
        assert_eq!(bad_pause.code, "INVALID_ARGUMENT");

        let configured = engine
            .control_request(
                "cursor_config",
                &json!({
                    "agent": "alpha",
                    "cursor": {
                        "enabled": false,
                        "style": "dot",
                        "accent": "#31A8FF",
                        "size": 32,
                        "travel_ms": 140
                    }
                }),
            )
            .unwrap();
        assert_eq!(configured["active_agent"], "alpha");
        assert_eq!(configured["profiles"].as_array().unwrap().len(), 1);
        assert!(
            !configured["renderer"]
                .as_object()
                .unwrap()
                .contains_key("caret"),
            "cursor_status renderer must omit null caret key (WhenWritingNull parity)"
        );
        assert!(
            !configured["profiles"][0]
                .as_object()
                .unwrap()
                .contains_key("travel_min_ms"),
            "cursor_status profile must omit null travel_min_ms key (WhenWritingNull parity)"
        );

        let after_remove = engine
            .control_request("cursor_remove", &json!({ "agent": "alpha" }))
            .unwrap();
        assert_eq!(after_remove["profiles"].as_array().unwrap().len(), 0);

        let _ = engine.control_request("control_end", &json!({}));
        engine.shutdown();
    }

    #[test]
    fn live_win32_window_capture_display_capture_and_wda_overlay_policy() {
        use std::sync::atomic::Ordering;
        use windows::Win32::Foundation::HINSTANCE;
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::Graphics::Gdi::UpdateWindow;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
            GetWindowDisplayAffinity, PeekMessageW, ShowWindow, TranslateMessage, MSG, PM_REMOVE,
            SW_SHOWNOACTIVATE, WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW,
            WS_POPUP,
        };
        use windows_core::w;

        let _serial = GLOBAL_TEST_GATE.lock().unwrap_or_else(|e| e.into_inner());
        let engine = VisionEngine::new();
        engine.clear_user_stopped();

        // 1. Display enumeration & live display capture
        let displays = enumerate_displays();
        assert!(!displays.is_empty());
        let primary_id = &displays[0].id;
        if is_interactive_desktop() {
            let disp_cap = engine
                .capture_display(
                    primary_id,
                    &json!({
                        "max_dimension": 400,
                        "region": { "x": 0, "y": 0, "width": 320, "height": 200 }
                    }),
                )
                .expect("primary display capture should succeed on interactive desktop");
            assert_eq!(disp_cap["mode"], "display");
            assert_eq!(disp_cap["display_id"], primary_id.as_str());
            assert!(disp_cap["capture_id"].as_str().unwrap().starts_with("c-"));
            assert!(disp_cap["image"].as_str().unwrap().len() > 64);
        }

        // 2. Live Win32 test window capture (WGC / PrintWindow + Hybrid Set-of-Marks)
        // SAFETY: Creates a temporary non-activating Win32 STATIC window, captures it, and destroys it.
        unsafe {
            let hmod = GetModuleHandleW(None).unwrap_or_default();
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("AGY Rust Vision Capture Fixture"),
                WS_OVERLAPPEDWINDOW | WS_POPUP,
                80,
                80,
                360,
                220,
                None,
                None,
                HINSTANCE(hmod.0),
                None,
            )
            .expect("should create temporary Win32 fixture window");
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = UpdateWindow(hwnd);
            let mut msg = MSG::default();
            for _ in 0..16 {
                if !PeekMessageW(&mut msg, hwnd, 0, 0, PM_REMOVE).as_bool() {
                    break;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            let wr = window_rect(hwnd).unwrap();
            let cap = engine
                .capture_window(
                    hwnd_to_isize(hwnd),
                    "w-test-1",
                    &json!({
                        "mode": "window",
                        "max_dimension": 600,
                        "annotate": true,
                        "uia_controls": [
                            {
                                "ref": "@test:1",
                                "role": "button",
                                "name": "OK",
                                "bounds": {
                                    "x": wr.left + 20,
                                    "y": wr.top + 40,
                                    "width": 90,
                                    "height": 32
                                }
                            }
                        ]
                    }),
                )
                .expect("window capture with Set-of-Marks should succeed");

            let cap_id = cap["capture_id"].as_str().unwrap();
            assert_eq!(cap["window_id"], "w-test-1");
            assert_eq!(cap["marks"].as_array().unwrap().len(), 1);
            assert!(cap["image"].as_str().unwrap().len() > 64);

            // Resolve Set-of-Marks mark #1 via `control_request("resolve_capture")` and consume
            let resolved = engine
                .control_request(
                    "resolve_capture",
                    &json!({
                        "capture_id": cap_id,
                        "window_id": "w-test-1",
                        "hwnd": hwnd_to_isize(hwnd),
                        "mark": 1,
                        "consume": true
                    }),
                )
                .expect("resolve_capture mark #1 should succeed");
            assert_eq!(resolved["ref"], "@test:1");
            assert_eq!(resolved["name"], "OK");

            // Consumed capture_id cannot be used twice
            let consumed_err = engine
                .control_request(
                    "resolve_capture",
                    &json!({
                        "capture_id": cap_id,
                        "window_id": "w-test-1",
                        "mark": 1
                    }),
                )
                .unwrap_err();
            assert_eq!(consumed_err.code, "STALE_CAPTURE");

            // Repeat WGC capture reuses the warm slot and disposes cleanly
            if wgc_is_supported() {
                let mut target_hwnd = hwnd;
                let b1 = capture_window_wgc_or_printwindow(target_hwnd, 2200).unwrap();
                let mut slots_after_1 = warm_wgc_slot_count();
                if slots_after_1 == 0 {
                    let fg = GetForegroundWindow();
                    if !fg.0.is_null() {
                        target_hwnd = fg;
                        let _ = capture_window_wgc_or_printwindow(target_hwnd, 2200);
                        slots_after_1 = warm_wgc_slot_count();
                    }
                }
                if slots_after_1 >= 1 {
                    let b_first = capture_window_wgc_or_printwindow(target_hwnd, 2200).unwrap();
                    let b_second = capture_window_wgc_or_printwindow(target_hwnd, 2200).unwrap();
                    assert_eq!(b_first.width, b_second.width);
                    assert_eq!(b_first.height, b_second.height);
                    dispose_shared_d3d11();
                    assert_eq!(warm_wgc_slot_count(), 0);
                } else {
                    assert!(b1.width > 0 && b1.height > 0);
                }
            }

            let _ = DestroyWindow(hwnd);
        }

        // 3. Dual Cursor Policy & WDA_EXCLUDEFROMCAPTURE verification on live overlay HWNDs
        if is_interactive_desktop() {
            let started = engine
                .control_request("control_start", &json!({ "operation": "control_start" }))
                .unwrap();
            // Read-only start keeps overlay inactive (`active == false`, `flow_latched == false`)
            assert_eq!(started["active"], false);
            assert_eq!(started["armed"], true);
            assert_eq!(started["flow_latched"], false);

            // Browser virtual-cursor lease suppresses screen border/banner
            let lease = engine
                .presentation_request(&json!({
                    "operation": "begin",
                    "virtual_cursor": true,
                    "label": "Browser Virtual Test"
                }))
                .expect("browser virtual lease should start");
            let token = lease["token"].as_str().unwrap();

            let browser_status = engine
                .control_request("control_status", &json!({}))
                .unwrap();
            assert_eq!(browser_status["active"], true);
            assert_eq!(browser_status["screen_border_suppressed"], true);

            // Verify every created overlay HWND is recognized by `owns_overlay_window`
            // and has `WDA_EXCLUDEFROMCAPTURE` set so captures never photograph overlays!
            let table = engine.overlay().shared_hwnds();
            for raw_hwnd in [
                table.border.load(Ordering::Acquire),
                table.banner.load(Ordering::Acquire),
                table.pointer.load(Ordering::Acquire),
                table.highlight.load(Ordering::Acquire),
                table.custom.load(Ordering::Acquire),
            ] {
                assert!(raw_hwnd != 0, "overlay HWND should be created");
                assert!(engine.owns_overlay_window(raw_hwnd));
                let mut affinity = 0u32;
                // SAFETY: `raw_hwnd` is a live owned overlay HWND while the presentation thread is running.
                unsafe {
                    GetWindowDisplayAffinity(hwnd_from_isize(raw_hwnd), &mut affinity)
                        .expect("GetWindowDisplayAffinity should succeed");
                }
                assert_eq!(
                    affinity, WDA_EXCLUDEFROMCAPTURE.0,
                    "overlay HWND must have WDA_EXCLUDEFROMCAPTURE"
                );
            }

            let tab_vis = engine
                .presentation_request(&json!({
                    "operation": "tab_visibility",
                    "tab_id": "t1",
                    "visible": false
                }))
                .unwrap();
            assert_eq!(tab_vis["tab_visible"], false);

            let released = engine
                .presentation_request(&json!({
                    "operation": "end",
                    "token": token
                }))
                .unwrap();
            assert_eq!(released["released"], true);

            let ended = engine
                .control_request("control_end", &json!({ "operation": "control_end" }))
                .unwrap();
            assert_eq!(ended["active"], false);
        }

        engine.shutdown();
    }

    #[test]
    fn browser_process_filter_title_badge_matching_and_z_order_occlusion_guard() {
        use crate::hooks::is_interactive_desktop;
        use crate::overlay::{
            browser_window_title_matches_tab, is_browser_cursor_rect_unobscured,
            is_matching_browser_process,
        };
        use crate::types::{hwnd_to_isize, RectI};
        use crate::OverlayHwndTable;
        use std::sync::atomic::Ordering;
        use windows::Win32::Foundation::HINSTANCE;
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, SetWindowPos, ShowWindow, HWND_TOPMOST, SWP_NOACTIVATE,
            SWP_NOMOVE, SWP_NOSIZE, SW_SHOWNOACTIVATE, WINDOW_EX_STYLE, WS_EX_NOACTIVATE,
            WS_EX_TOOLWINDOW, WS_POPUP,
        };
        use windows_core::w;

        // 1. Non-browser processes (test runner, Antigravity.exe, Electron apps) must NEVER match Chrome/Edge
        assert!(!is_matching_browser_process(std::process::id(), Some("chrome")));
        assert!(!is_matching_browser_process(std::process::id(), Some("edge")));
        assert!(!is_matching_browser_process(std::process::id(), None));

        // 2. Notification badge toggles must match (zero flicker) while unrelated tabs/profiles reject
        assert!(browser_window_title_matches_tab(
            "(1) Facebook - Google Chrome",
            "Facebook"
        ));
        assert!(browser_window_title_matches_tab(
            "Facebook - Google Chrome",
            "(24) Facebook"
        ));
        assert!(!browser_window_title_matches_tab(
            "Zalo - Nguyễn Văn Đức - Google Chrome",
            "Facebook"
        ));
        assert!(!browser_window_title_matches_tab(
            "Nghiên Cứu Google Ads - Antigravity",
            "Google Ads - Trình quản lý"
        ));

        // 3. Live Win32 Z-order occlusion test (verifies our own topmost overlay HWND does NOT obscure anchor,
        //    whereas a foreign or sibling same-PID window covering anchor immediately reports obscured!)
        if is_interactive_desktop() {
            unsafe {
                let hmod = GetModuleHandleW(None).unwrap_or_default();
                let make_box = |x: i32, y: i32| {
                    CreateWindowExW(
                        WINDOW_EX_STYLE(WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0),
                        w!("STATIC"),
                        w!("agy-z-test"),
                        WS_POPUP,
                        x,
                        y,
                        180,
                        180,
                        None,
                        None,
                        HINSTANCE(hmod.0),
                        None,
                    )
                    .expect("test popup window")
                };

                // Place test windows off-screen at (-3000, -3000) so 0 pixels ever flash on the user's monitor
                // and no desktop app window overlaps the test coordinates.
                let anchor = make_box(-3000, -3000);
                let fake_overlay = make_box(-3000, -3000);

                let table = OverlayHwndTable::default();
                table
                    .pointer
                    .store(hwnd_to_isize(fake_overlay), Ordering::Release);

                let _ = ShowWindow(anchor, SW_SHOWNOACTIVATE);
                let _ = ShowWindow(fake_overlay, SW_SHOWNOACTIVATE);
                let _ = SetWindowPos(
                    anchor,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                let _ = SetWindowPos(
                    fake_overlay,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );

                let guard = RectI::from_xywh(-2960, -2960, 48, 48);
                assert!(
                    is_browser_cursor_rect_unobscured(guard, anchor, &table),
                    "owned topmost pointer overlay must be skipped during Z-order occlusion walk"
                );

                // Now show a normal non-toolwindow covering window above `anchor`
                let covering_normal = CreateWindowExW(
                    WINDOW_EX_STYLE(WS_EX_NOACTIVATE.0),
                    w!("STATIC"),
                    w!("agy-covering-normal"),
                    WS_POPUP,
                    -3000,
                    -3000,
                    180,
                    180,
                    None,
                    None,
                    HINSTANCE(hmod.0),
                    None,
                )
                .expect("covering normal popup");
                let _ = ShowWindow(covering_normal, SW_SHOWNOACTIVATE);
                let _ = SetWindowPos(
                    covering_normal,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );

                assert!(
                    !is_browser_cursor_rect_unobscured(guard, anchor, &table),
                    "covering top-level window (even same PID!) must immediately mark browser cursor obscured"
                );

                let _ = DestroyWindow(covering_normal);
                let _ = DestroyWindow(fake_overlay);
                let _ = DestroyWindow(anchor);
            }
        }
    }
}
