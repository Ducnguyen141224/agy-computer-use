use crate::canvas::{
    build_pointer_aura, draw_text_mask_aligned, paint_highlight_frame_into, paint_pointer_frame,
    paint_screen_frame, paint_status_banner, LayeredSurface, PremultipliedBgraCanvas, RawBitmap,
    CUE_DURATION_MS, HIGHLIGHT_PAD, POINTER_INSET, POINTER_SIDE,
};
use crate::hooks::{
    ensure_interactive_desktop, is_interactive_desktop, SafetyController, FADE_OUT_MS,
    FLOW_HOLD_MS, IDLE_HIDE_MS,
};
use crate::trajectory::{CustomCursorMotion, MinimumJerkTrajectory};
use crate::types::{
    enumerate_displays, extended_frame_bounds, foreground_window, get_display_metrics_for_point,
    get_display_metrics_for_rect, hwnd_from_isize, hwnd_to_isize, is_valid_window,
    is_window_cloaked, is_window_minimized, is_window_visible, json_bool, json_f64, json_i32,
    json_str, physical_cursor_pos, primary_display_bounds, set_physical_cursor_pos,
    virtual_screen_bounds, window_class_name, window_pid, window_rect, window_title, ColorArgb,
    PointF, PointI, PointerCue, PresentationTheme, RectI,
};
use agy_protocol::{AgyError, AgyResult};
use base64::Engine;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::fs;
use std::mem::size_of;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use uuid::Uuid;
use windows::Win32::Foundation::{
    CloseHandle, BOOL, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    CreateEventW, CreateWaitableTimerExW, GetCurrentThread, GetCurrentThreadId, OpenProcess,
    QueryFullProcessImageNameW, ResetEvent, SetEvent, SetThreadPriority, SetWaitableTimer,
    WaitForMultipleObjects, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    THREAD_PRIORITY_ABOVE_NORMAL,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumChildWindows,
    EnumWindows, GetMessageW, GetTopWindow, GetWindow, GetWindowLongW, PeekMessageW,
    PostThreadMessageW, RegisterClassExW, SetTimer, SetWindowDisplayAffinity, SetWindowPos,
    ShowWindow, TranslateMessage, GWL_EXSTYLE, GW_HWNDNEXT, GW_OWNER, HWND_NOTOPMOST,
    HWND_TOPMOST, MSG, PM_NOREMOVE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_HIDE,
    SW_SHOWNOACTIVATE, WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_QUIT,
    WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};
use windows_core::{w, PCWSTR, PWSTR};

const WM_PRESENTATION_CMD: u32 = WM_APP + 10;
const WM_PRESENTATION_FRAME: u32 = WM_APP + 11;
const HOUSEKEEPING_TIMER_ID: usize = 0x4147;

const DESKTOP_HOLD_MS: f64 = 1100.0;
const VIRTUAL_HOLD_MS: f64 = 580.0;
const HIGHLIGHT_FADE_MS: f64 = 220.0;
const HIGHLIGHT_STEADY_ALPHA: u8 = 215;

// --- High-precision 180..240 Hz waitable frame clock ---

struct HighResFrameClock {
    active_evt: HANDLE,
    stop_evt: HANDLE,
    target_hz: Arc<AtomicI32>,
    queued: Arc<AtomicBool>,
    high_resolution: bool,
    join: Option<JoinHandle<()>>,
}

// SAFETY: Owns Win32 Event handles synchronized via atomic operations and `JoinHandle`.
unsafe impl Send for HighResFrameClock {}

impl HighResFrameClock {
    fn new(gui_thread_id: u32, queued: Arc<AtomicBool>) -> AgyResult<Self> {
        // SAFETY: Creates kernel events and a `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` timer handle.
        unsafe {
            let active_evt = CreateEventW(None, true, false, PCWSTR::null()).map_err(|e| {
                AgyError::new(
                    "PRESENTATION_UNAVAILABLE",
                    format!("Could not create frame clock active event: {e}"),
                )
            })?;
            let stop_evt = CreateEventW(None, true, false, PCWSTR::null()).map_err(|e| {
                let _ = CloseHandle(active_evt);
                AgyError::new(
                    "PRESENTATION_UNAVAILABLE",
                    format!("Could not create frame clock stop event: {e}"),
                )
            })?;
            let mut high_res = true;
            let timer = match CreateWaitableTimerExW(None, PCWSTR::null(), 2, 0x1F_0003) {
                Ok(h) if !h.0.is_null() => h,
                _ => {
                    high_res = false;
                    CreateWaitableTimerExW(None, PCWSTR::null(), 0, 0x1F_0003).map_err(|e| {
                        let _ = CloseHandle(active_evt);
                        let _ = CloseHandle(stop_evt);
                        AgyError::new(
                            "PRESENTATION_UNAVAILABLE",
                            format!("Frame pacing timer is unavailable: {e}"),
                        )
                    })?
                }
            };

            let target_hz = Arc::new(AtomicI32::new(180));
            let hz_clone = Arc::clone(&target_hz);
            let queued_clone = Arc::clone(&queued);
            let active_raw = active_evt.0 as isize;
            let stop_raw = stop_evt.0 as isize;
            let timer_raw = timer.0 as isize;

            let join = thread::Builder::new()
                .name("AGY pointer frame clock".to_string())
                .spawn(move || {
                    let active_h = HANDLE(active_raw as *mut c_void);
                    let stop_h = HANDLE(stop_raw as *mut c_void);
                    let timer_h = HANDLE(timer_raw as *mut c_void);
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);

                    let clock_origin = Instant::now();
                    let mut next_deadline_ns: u128 = 0;

                    loop {
                        let gate_handles = [stop_h, active_h];
                        let w = WaitForMultipleObjects(&gate_handles, false, u32::MAX);
                        if w == WAIT_OBJECT_0 {
                            break;
                        }
                        let hz = hz_clone.load(Ordering::Relaxed).clamp(60, 240) as u128;
                        let period_ns = (1_000_000_000u128 / hz).max(1_000_000);
                        let now_ns = clock_origin.elapsed().as_nanos();
                        if next_deadline_ns + period_ns <= now_ns
                            || next_deadline_ns > now_ns + period_ns * 4
                        {
                            next_deadline_ns = now_ns;
                        }

                        if !queued_clone.swap(true, Ordering::AcqRel) {
                            let _ = PostThreadMessageW(
                                gui_thread_id,
                                WM_PRESENTATION_FRAME,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }

                        next_deadline_ns += period_ns;
                        let after_ns = clock_origin.elapsed().as_nanos();
                        let wait_ns = next_deadline_ns.saturating_sub(after_ns);
                        let due_100ns: i64 = if wait_ns > 150_000 {
                            -((wait_ns / 100) as i64)
                        } else {
                            -1_500
                        };
                        if SetWaitableTimer(timer_h, &due_100ns, 0, None, None, false).is_err() {
                            break;
                        }
                        let sleep_handles = [stop_h, timer_h];
                        if WaitForMultipleObjects(&sleep_handles, false, u32::MAX) == WAIT_OBJECT_0
                        {
                            break;
                        }
                    }
                    let _ = CloseHandle(timer_h);
                })
                .map_err(|e| {
                    let _ = CloseHandle(timer);
                    let _ = CloseHandle(active_evt);
                    let _ = CloseHandle(stop_evt);
                    AgyError::new(
                        "PRESENTATION_UNAVAILABLE",
                        format!("Could not spawn frame clock thread: {e}"),
                    )
                })?;

            Ok(Self {
                active_evt,
                stop_evt,
                target_hz,
                queued,
                high_resolution: high_res,
                join: Some(join),
            })
        }
    }

    fn set_target_hz(&self, hz: i32) {
        self.target_hz.store(hz.clamp(60, 240), Ordering::Relaxed);
    }

    fn target_hz(&self) -> i32 {
        self.target_hz.load(Ordering::Relaxed)
    }

    fn wake(&self) {
        // SAFETY: Signals the owned manual-reset `active_evt`.
        unsafe {
            let _ = SetEvent(self.active_evt);
        }
    }

    fn rest(&self) {
        // SAFETY: Resets the owned manual-reset `active_evt`.
        unsafe {
            let _ = ResetEvent(self.active_evt);
        }
        self.queued.store(false, Ordering::Release);
    }
}

impl Drop for HighResFrameClock {
    fn drop(&mut self) {
        // SAFETY: Signals `stop_evt`, joins clock thread, and closes owned kernel event handles.
        unsafe {
            let _ = SetEvent(self.stop_evt);
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
            if !self.active_evt.0.is_null() {
                let _ = CloseHandle(self.active_evt);
            }
            if !self.stop_evt.0.is_null() {
                let _ = CloseHandle(self.stop_evt);
            }
        }
    }
}

// --- Custom Multi-Agent Cursor Profile ---

#[derive(Debug, Clone)]
pub struct CursorProfile {
    pub enabled: bool,
    pub style: String,
    pub accent: String,
    pub fill: String,
    pub rim: String,
    pub size: i32,
    pub label: String,
    pub max_words: usize,
    pub labels: bool,
    pub travel_ms: i32,
    pub dwell_ms: i32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    pub png: Option<Arc<RawBitmap>>,
    pub ripple: bool,
    pub highlight: bool,
    pub caret: bool,
    pub travel_min_ms: Option<i32>,
    pub travel_max_ms: Option<i32>,
    pub bow: f64,
    pub overshoot: f64,
    pub tremor: f64,
    pub motion_seed: i32,
    pub pause_ms: i32,
    pub pointer_png: Option<Arc<RawBitmap>>,
    pub pointer_hotspot_x: i32,
    pub pointer_hotspot_y: i32,
}

impl CursorProfile {
    pub fn default_for_agent(agent: &str) -> Self {
        Self {
            enabled: true,
            style: "arrow".to_string(),
            accent: PresentationTheme::EDGE_HEX.to_string(),
            fill: "#111111".to_string(),
            rim: PresentationTheme::ICE_HEX.to_string(),
            size: 26,
            label: agent.to_string(),
            max_words: 6,
            labels: true,
            travel_ms: 120,
            dwell_ms: 1500,
            hotspot_x: 0,
            hotspot_y: 0,
            png: None,
            ripple: true,
            highlight: true,
            caret: true,
            travel_min_ms: None,
            travel_max_ms: None,
            bow: 0.0,
            overshoot: 0.0,
            tremor: 0.0,
            motion_seed: 0,
            pause_ms: 0,
            pointer_png: None,
            pointer_hotspot_x: 0,
            pointer_hotspot_y: 0,
        }
    }
}

struct CustomMarkerRuntime {
    profile: CursorProfile,
    motion: CustomCursorMotion,
    pulse_at_ms: Option<f64>,
    highlighted_at_ms: Option<f64>,
    highlight_rect: RectI,
    caret_rect: Option<RectI>,
    pressable: bool,
}

// --- Click-through Layered Window Helper ---

static OVERLAY_CLASS_ONCE: OnceLock<Result<(), String>> = OnceLock::new();

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCHITTEST {
        return LRESULT(-1); // HTTRANSPARENT
    }
    if msg == WM_MOUSEACTIVATE {
        return LRESULT(3); // MA_NOACTIVATE
    }
    // SAFETY: Standard Win32 default window procedure.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn ensure_overlay_window_class() -> AgyResult<()> {
    let res = OVERLAY_CLASS_ONCE.get_or_init(|| {
        // SAFETY: Registers a process-local Win32 window class with `overlay_wnd_proc` once.
        unsafe {
            let hmod = GetModuleHandleW(None).unwrap_or_default();
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(overlay_wnd_proc),
                hInstance: HINSTANCE(hmod.0),
                lpszClassName: w!("AgyLayeredOverlayWindow"),
                ..Default::default()
            };
            let atom = RegisterClassExW(&wc);
            if atom == 0 {
                Err("RegisterClassExW failed for AgyLayeredOverlayWindow.".to_string())
            } else {
                Ok(())
            }
        }
    });
    res.as_ref()
        .copied()
        .map_err(|msg| AgyError::new("PRESENTATION_UNAVAILABLE", msg.clone()))
}

fn create_click_through_layered_window(title: &str, bounds: RectI) -> AgyResult<HWND> {
    ensure_overlay_window_class()?;
    let title_wide: Vec<u16> = format!("{title}\0").encode_utf16().collect();
    let ex_style =
        WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
    // SAFETY: Creates an owned popup window on the calling GUI thread and immediately applies
    // `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` so screen/window captures never photograph it.
    unsafe {
        let hmod = GetModuleHandleW(None).unwrap_or_default();
        let hwnd = CreateWindowExW(
            ex_style,
            w!("AgyLayeredOverlayWindow"),
            PCWSTR(title_wide.as_ptr()),
            WS_POPUP,
            bounds.left,
            bounds.top,
            bounds.width().max(1),
            bounds.height().max(1),
            None,
            None,
            HINSTANCE(hmod.0),
            None,
        )
        .map_err(|e| {
            AgyError::new(
                "PRESENTATION_UNAVAILABLE",
                format!("Could not create overlay window '{title}': {e}"),
            )
        })?;
        // Exclude from WGC / PrintWindow / BitBlt screen captures!
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        Ok(hwnd)
    }
}

#[inline]
fn show_topmost_noactivate(hwnd: HWND, visible: &mut bool) {
    if hwnd.0.is_null() {
        return;
    }
    // SAFETY: Shows and restacks `hwnd` topmost without stealing focus or moving/resizing.
    unsafe {
        if !*visible {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            *visible = true;
        }
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

#[inline]
fn hide_window(hwnd: HWND, visible: &mut bool) {
    if !hwnd.0.is_null() && *visible {
        // SAFETY: Hides the owned overlay HWND on its owning GUI thread.
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        *visible = false;
    }
}

// --- Dedicated GUI Thread Presentation State ---

struct BorderLayer {
    hwnd: HWND,
    visible: bool,
    surface: Option<LayeredSurface>,
    canvas: Option<PremultipliedBgraCanvas>,
    drawn_bounds: RectI,
    current_alpha: u8,
    paints: u64,
}

struct BannerLayer {
    hwnd: HWND,
    visible: bool,
    surface: Option<LayeredSurface>,
    canvas: Option<PremultipliedBgraCanvas>,
    drawn_bounds: RectI,
    drawn_caption: Option<String>,
    current_alpha: u8,
}

struct HighlightLayer {
    hwnd: HWND,
    visible: bool,
    surface: Option<LayeredSurface>,
    canvas: Option<PremultipliedBgraCanvas>,
    target_bounds: RectI,
    viewport_clip: Option<RectI>,
    hold_ms: f64,
    started_at_ms: f64,
    last_alpha: u8,
    hidden: bool,
}

struct PointerLayer {
    hwnd: HWND,
    visible: bool,
    surface: LayeredSurface,
    canvas: PremultipliedBgraCanvas,
    aura: PremultipliedBgraCanvas,
    rendered_scale: f32,
    current_display_hz: i32,
    trajectory: MinimumJerkTrajectory,
    active_cue: PointerCue,
    cue_at_ms: f64,
    last_frame_ms: f64,
    intervals: VecDeque<f64>,
    frames: u64,
    last_virtual_point: Option<PointF>,
    last_active_ms: f64,
    viewport_clip: Option<RectI>,
    last_os_x: i32,
    last_os_y: i32,
    drive_os_cursor: bool,
    virtual_cursor_mode: bool,
    overlay_alpha: u8,
    hidden: bool,
}

struct CustomOverlayLayer {
    hwnd: HWND,
    visible: bool,
    surface: Option<LayeredSurface>,
    canvas: Option<PremultipliedBgraCanvas>,
    drawn_bounds: RectI,
    markers: HashMap<String, CustomMarkerRuntime>,
    active_agent: String,
    enabled: bool,
    suspended: bool,
}

struct GuiThreadState {
    clock_origin: Instant,
    frame_clock: HighResFrameClock,
    border: BorderLayer,
    banner: BannerLayer,
    highlight: HighlightLayer,
    pointer: PointerLayer,
    custom: CustomOverlayLayer,
    pinned_banner: Option<String>,
    transient_banner: Option<String>,
    active_banner_monitor: Option<RectI>,
    active_banner_ms: f64,
    fade_started_ms: Option<f64>,
    // Browser tab-scoped virtual cursor tracking
    browser_anchor_hwnd: HWND,
    browser_viewport_rect: RectI,
    browser_tab_id: Option<String>,
    browser_title: Option<String>,
    browser_tab_visible: bool,
    last_browser_cue_ms: f64,
    last_browser_rect_check_ms: f64,
    // Atomic mirrors read lock-free by `status()` / `owns_overlay_window()`
    shared_hwnds: Arc<OverlayHwndTable>,
}

#[derive(Default)]
pub struct OverlayHwndTable {
    pub border: AtomicIsize,
    pub banner: AtomicIsize,
    pub pointer: AtomicIsize,
    pub highlight: AtomicIsize,
    pub custom: AtomicIsize,
    pub border_visible: AtomicBool,
    pub pointer_visible: AtomicBool,
    pub custom_visible: AtomicBool,
    pub border_paints: AtomicU64,
}

impl OverlayHwndTable {
    #[inline]
    pub fn owns(&self, hwnd: isize) -> bool {
        hwnd != 0
            && (hwnd == self.border.load(Ordering::Acquire)
                || hwnd == self.banner.load(Ordering::Acquire)
                || hwnd == self.pointer.load(Ordering::Acquire)
                || hwnd == self.highlight.load(Ordering::Acquire)
                || hwnd == self.custom.load(Ordering::Acquire))
    }
}

enum GuiCommand {
    WakeSession {
        caption: Option<String>,
        virtual_cursor: bool,
        reply: mpsc::Sender<AgyResult<()>>,
    },
    EndTask {
        reply: mpsc::Sender<()>,
    },
    ForceRestAll,
    SetBanner {
        text: Option<String>,
        pinned: bool,
    },
    FocusMonitor {
        point: PointI,
    },
    BindBrowserViewport {
        hwnd: isize,
        render_rect: RectI,
        tab_id: Option<String>,
        tab_visible: bool,
        tab_title: Option<String>,
    },
    SetBrowserTabVisibility {
        tab_id: Option<String>,
        visible: bool,
    },
    Approach {
        bounds: Option<RectI>,
        point: Option<PointI>,
        pulse: bool,
        pressable: bool,
        caption: Option<String>,
        immediate: bool,
        cue: PointerCue,
        virtual_cursor: bool,
        reply: mpsc::Sender<u32>,
    },
    MovePointerOnly {
        point: PointI,
        pulse: bool,
        immediate: bool,
        handoff: Option<mpsc::Sender<()>>,
    },
    TriggerCue {
        cue: PointerCue,
    },
    FlashHighlight {
        bounds: RectI,
        virtual_cursor: bool,
    },
    UpdateCaret {
        caret: Option<RectI>,
    },
    SetCustomProfiles {
        profiles: HashMap<String, CursorProfile>,
        active_agent: String,
        reply: mpsc::Sender<()>,
    },
    SelectAgent {
        agent: String,
    },
    QueryMetrics {
        reply: mpsc::Sender<Value>,
    },
    QueryCustomRenderState {
        reply: mpsc::Sender<(Value, i32)>,
    },
    Shutdown {
        reply: mpsc::Sender<()>,
    },
}

impl GuiThreadState {
    fn new(
        gui_thread_id: u32,
        frame_queued: Arc<AtomicBool>,
        shared_hwnds: Arc<OverlayHwndTable>,
    ) -> AgyResult<Self> {
        let vs = virtual_screen_bounds();
        let border_hwnd = create_click_through_layered_window("AGY control indicator", vs)?;
        let banner_hwnd = create_click_through_layered_window(
            "AGY status banner",
            RectI::from_xywh(0, 0, 720, 96),
        )?;
        let highlight_hwnd = create_click_through_layered_window(
            "AGY target highlight",
            RectI::from_xywh(0, 0, 64, 64),
        )?;
        let pointer_hwnd = create_click_through_layered_window(
            "AGY animated pointer",
            RectI::from_xywh(0, 0, POINTER_SIDE as i32, POINTER_SIDE as i32),
        )?;
        let custom_hwnd = create_click_through_layered_window("AGY cursor presentation", vs)?;

        shared_hwnds
            .border
            .store(hwnd_to_isize(border_hwnd), Ordering::Release);
        shared_hwnds
            .banner
            .store(hwnd_to_isize(banner_hwnd), Ordering::Release);
        shared_hwnds
            .highlight
            .store(hwnd_to_isize(highlight_hwnd), Ordering::Release);
        shared_hwnds
            .pointer
            .store(hwnd_to_isize(pointer_hwnd), Ordering::Release);
        shared_hwnds
            .custom
            .store(hwnd_to_isize(custom_hwnd), Ordering::Release);

        let cur = physical_cursor_pos().unwrap_or(PointI::new(vs.left + 200, vs.top + 200));
        let disp = get_display_metrics_for_point(cur);
        let init_scale = disp.scale.clamp(1.0, 2.0);
        let pointer_surface = LayeredSurface::new(POINTER_SIDE, POINTER_SIDE)?;
        let pointer_canvas = PremultipliedBgraCanvas::new(POINTER_SIDE, POINTER_SIDE);
        let aura = build_pointer_aura(init_scale);

        let frame_clock = HighResFrameClock::new(gui_thread_id, frame_queued)?;
        frame_clock.set_target_hz(disp.target_clock_hz);

        // SAFETY: Installs a lightweight 16ms housekeeping timer on `border_hwnd` for fade-out & tab checks.
        unsafe {
            let _ = SetTimer(border_hwnd, HOUSEKEEPING_TIMER_ID, 16, None);
        }

        Ok(Self {
            clock_origin: Instant::now(),
            frame_clock,
            border: BorderLayer {
                hwnd: border_hwnd,
                visible: false,
                surface: None,
                canvas: None,
                drawn_bounds: RectI::default(),
                current_alpha: 255,
                paints: 0,
            },
            banner: BannerLayer {
                hwnd: banner_hwnd,
                visible: false,
                surface: None,
                canvas: None,
                drawn_bounds: RectI::default(),
                drawn_caption: None,
                current_alpha: 255,
            },
            highlight: HighlightLayer {
                hwnd: highlight_hwnd,
                visible: false,
                surface: None,
                canvas: None,
                target_bounds: RectI::default(),
                viewport_clip: None,
                hold_ms: DESKTOP_HOLD_MS,
                started_at_ms: 0.0,
                last_alpha: 255,
                hidden: true,
            },
            pointer: PointerLayer {
                hwnd: pointer_hwnd,
                visible: false,
                surface: pointer_surface,
                canvas: pointer_canvas,
                aura,
                rendered_scale: init_scale,
                current_display_hz: disp.refresh_hz,
                trajectory: MinimumJerkTrajectory::new(PointF::new(cur.x as f32, cur.y as f32)),
                active_cue: PointerCue::None,
                cue_at_ms: -1000.0,
                last_frame_ms: 0.0,
                intervals: VecDeque::with_capacity(256),
                frames: 0,
                last_virtual_point: None,
                last_active_ms: 0.0,
                viewport_clip: None,
                last_os_x: i32::MIN,
                last_os_y: i32::MIN,
                drive_os_cursor: false,
                virtual_cursor_mode: false,
                overlay_alpha: 255,
                hidden: true,
            },
            custom: CustomOverlayLayer {
                hwnd: custom_hwnd,
                visible: false,
                surface: None,
                canvas: None,
                drawn_bounds: RectI::default(),
                markers: HashMap::new(),
                active_agent: "default".to_string(),
                enabled: false,
                suspended: true,
            },
            pinned_banner: None,
            transient_banner: None,
            active_banner_monitor: None,
            active_banner_ms: 0.0,
            fade_started_ms: None,
            browser_anchor_hwnd: HWND::default(),
            browser_viewport_rect: RectI::default(),
            browser_tab_id: None,
            browser_title: None,
            browser_tab_visible: true,
            last_browser_cue_ms: 0.0,
            last_browser_rect_check_ms: 0.0,
            shared_hwnds,
        })
    }

    #[inline]
    fn now_ms(&self) -> f64 {
        self.clock_origin.elapsed().as_secs_f64() * 1000.0
    }

    fn sync_shared_visibility(&self) {
        self.shared_hwnds
            .border_visible
            .store(self.border.visible, Ordering::Release);
        self.shared_hwnds.pointer_visible.store(
            self.pointer.visible && !self.pointer.hidden,
            Ordering::Release,
        );
        self.shared_hwnds
            .custom_visible
            .store(self.custom.visible, Ordering::Release);
        self.shared_hwnds
            .border_paints
            .store(self.border.paints, Ordering::Release);
    }

    fn current_banner_text(&self) -> Option<&str> {
        self.pinned_banner
            .as_deref()
            .or(self.transient_banner.as_deref())
    }

    fn clear_browser_binding(&mut self) {
        self.browser_anchor_hwnd = HWND::default();
        self.browser_viewport_rect = RectI::default();
        self.browser_tab_id = None;
        self.browser_title = None;
        self.browser_tab_visible = true;
        self.last_browser_cue_ms = 0.0;
    }

    fn can_render_browser_overlay(&self) -> bool {
        let safety = SafetyController::global();
        if safety.is_paused() || !safety.is_active() {
            return false;
        }
        if !self.browser_tab_visible {
            return false;
        }
        let now = self.now_ms();
        if safety.owners_count() == 0
            && self.last_browser_cue_ms > 0.0
            && (now - self.last_browser_cue_ms) > (FLOW_HOLD_MS as f64)
        {
            return false;
        }
        let hwnd = self.browser_anchor_hwnd;
        !(!hwnd.0.is_null()
            && (!is_valid_window(hwnd)
                || !is_window_visible(hwnd)
                || is_window_minimized(hwnd)
                || is_window_cloaked(hwnd)))
    }

    fn resolve_initial_banner_monitor(&mut self) -> RectI {
        let now = self.now_ms();
        if let Some(recent) = self.active_banner_monitor {
            if (now - self.active_banner_ms) < 8000.0 {
                return recent;
            }
        }
        let fg = foreground_window();
        if !fg.0.is_null() && !self.shared_hwnds.owns(hwnd_to_isize(fg)) {
            if let Some(wr) = window_rect(fg) {
                if !wr.is_empty() {
                    let m = get_display_metrics_for_rect(wr).bounds;
                    self.active_banner_monitor = Some(m);
                    self.active_banner_ms = now;
                    return m;
                }
            }
        }
        if let Some(cur) = physical_cursor_pos() {
            let m = get_display_metrics_for_point(cur).bounds;
            self.active_banner_monitor = Some(m);
            self.active_banner_ms = now;
            return m;
        }
        primary_display_bounds()
    }

    fn wake_border(&mut self) -> AgyResult<()> {
        let vs = virtual_screen_bounds();
        let w = vs.width().max(1) as u32;
        let h = vs.height().max(1) as u32;
        let needs_draw = self.border.surface.is_none() || self.border.drawn_bounds != vs;
        if needs_draw {
            let mut surf = LayeredSurface::new(w, h)?;
            let mut canvas = PremultipliedBgraCanvas::new(w, h);
            let displays = enumerate_displays();
            let mons: Vec<(RectI, f32)> = displays
                .iter()
                .map(|d| (d.bounds, get_display_metrics_for_rect(d.bounds).scale))
                .collect();
            paint_screen_frame(&mut canvas, PointI::new(vs.left, vs.top), &mons);
            surf.upload(&canvas)?;
            self.border.surface = Some(surf);
            self.border.canvas = Some(canvas);
            self.border.drawn_bounds = vs;
            self.border.paints += 1;
        }
        self.border.current_alpha = 255;
        if let Some(surf) = self.border.surface.as_ref() {
            surf.present(self.border.hwnd, vs.left, vs.top, 255)?;
        }
        show_topmost_noactivate(self.border.hwnd, &mut self.border.visible);
        Ok(())
    }

    fn set_border_alpha(&mut self, alpha: u8) {
        if self.border.current_alpha == alpha || !self.border.visible {
            return;
        }
        if let Some(surf) = self.border.surface.as_ref() {
            let vs = self.border.drawn_bounds;
            if surf
                .present(self.border.hwnd, vs.left, vs.top, alpha)
                .is_ok()
            {
                self.border.current_alpha = alpha;
            }
        }
    }

    fn show_banner(&mut self, alpha: u8, monitor: Option<RectI>) -> AgyResult<()> {
        let mon = monitor
            .filter(|b| !b.is_empty())
            .unwrap_or_else(primary_display_bounds);
        let scale = get_display_metrics_for_rect(mon).scale;
        let w = mon.width().min((720.0 * scale).round() as i32).max(64);
        let h = mon.height().min((96.0 * scale).round() as i32).max(40);
        let x = mon.left + (mon.width() - w) / 2;
        let y = mon.top;
        let target = RectI::from_xywh(x, y, w, h);
        let caption = self.current_banner_text().map(str::to_string);

        let needs_paint = self.banner.surface.is_none()
            || self.banner.drawn_bounds != target
            || self.banner.drawn_caption != caption;

        if needs_paint {
            let uw = w as u32;
            let uh = h as u32;
            if self
                .banner
                .surface
                .as_ref()
                .is_none_or(|s| s.width != uw || s.height != uh)
            {
                self.banner.surface = Some(LayeredSurface::new(uw, uh)?);
                self.banner.canvas = Some(PremultipliedBgraCanvas::new(uw, uh));
            }
            if let (Some(canvas), Some(surf)) =
                (self.banner.canvas.as_mut(), self.banner.surface.as_mut())
            {
                let _ = paint_status_banner(canvas, caption.as_deref(), scale);
                surf.upload(canvas)?;
            }
            self.banner.drawn_bounds = target;
            self.banner.drawn_caption = caption;
        }

        if needs_paint || self.banner.current_alpha != alpha || !self.banner.visible {
            if let Some(surf) = self.banner.surface.as_ref() {
                surf.present(self.banner.hwnd, target.left, target.top, alpha)?;
                self.banner.current_alpha = alpha;
            }
        }
        show_topmost_noactivate(self.banner.hwnd, &mut self.banner.visible);
        Ok(())
    }

    fn set_banner_alpha(&mut self, alpha: u8) {
        if !self.banner.visible || self.banner.current_alpha == alpha {
            return;
        }
        if let Some(surf) = self.banner.surface.as_ref() {
            let b = self.banner.drawn_bounds;
            if surf.present(self.banner.hwnd, b.left, b.top, alpha).is_ok() {
                self.banner.current_alpha = alpha;
            }
        }
    }

    fn rest_pointer(&mut self) {
        self.pointer.hidden = true;
        self.pointer.drive_os_cursor = false;
        self.pointer.overlay_alpha = 255;
        self.pointer.active_cue = PointerCue::None;
        self.pointer.cue_at_ms = -1000.0;
        hide_window(self.pointer.hwnd, &mut self.pointer.visible);
    }

    fn rest_highlight(&mut self) {
        self.highlight.hidden = true;
        hide_window(self.highlight.hwnd, &mut self.highlight.visible);
    }

    fn rest_all(&mut self) {
        self.fade_started_ms = None;
        self.frame_clock.rest();
        hide_window(self.border.hwnd, &mut self.border.visible);
        self.border.current_alpha = 255;
        hide_window(self.banner.hwnd, &mut self.banner.visible);
        self.banner.current_alpha = 255;
        self.rest_pointer();
        self.rest_highlight();
        self.custom.suspended = true;
        hide_window(self.custom.hwnd, &mut self.custom.visible);
        self.sync_shared_visibility();
    }

    fn restack_z_order(&mut self) {
        if self.border.visible {
            show_topmost_noactivate(self.border.hwnd, &mut self.border.visible);
        }
        if self.banner.visible {
            show_topmost_noactivate(self.banner.hwnd, &mut self.banner.visible);
        }
        if self.highlight.visible {
            show_topmost_noactivate(self.highlight.hwnd, &mut self.highlight.visible);
        }
        if self.pointer.visible {
            show_topmost_noactivate(self.pointer.hwnd, &mut self.pointer.visible);
        }
        if self.custom.visible {
            show_topmost_noactivate(self.custom.hwnd, &mut self.custom.visible);
        }
    }

    fn sync_pointer_display_metrics(&mut self, pt: PointI) {
        let disp = get_display_metrics_for_point(pt);
        self.pointer.current_display_hz = disp.refresh_hz;
        self.frame_clock.set_target_hz(disp.target_clock_hz);
        let scale = disp.scale.clamp(1.0, 2.0);
        if (scale - self.pointer.rendered_scale).abs() >= 0.05 {
            self.pointer.aura = build_pointer_aura(scale);
            self.pointer.rendered_scale = scale;
        }
    }

    fn wake_pointer(&mut self, initial_target: Option<PointI>, virtual_only: bool) {
        if self.custom.enabled {
            self.rest_pointer();
            return;
        }
        self.pointer.virtual_cursor_mode = virtual_only;
        if virtual_only {
            self.pointer.drive_os_cursor = false;
        }
        self.pointer.overlay_alpha = 255;
        if virtual_only && initial_target.is_none() {
            // Wait until a browser cue target arrives so no cursor spawns over the user's personal mouse.
            return;
        }
        if !self.pointer.hidden {
            if self.pointer.visible {
                show_topmost_noactivate(self.pointer.hwnd, &mut self.pointer.visible);
            }
            return;
        }
        let now = self.now_ms();
        let start_pt = if virtual_only {
            if let Some(recent) = self.pointer.last_virtual_point {
                if (now - self.pointer.last_active_ms) < 15_000.0 {
                    recent
                } else if let Some(init) = initial_target {
                    PointF::new((init.x - 96).max(0) as f32, (init.y - 64).max(0) as f32)
                } else {
                    recent
                }
            } else if let Some(init) = initial_target {
                PointF::new((init.x - 96).max(0) as f32, (init.y - 64).max(0) as f32)
            } else {
                PointF::new(0.0, 0.0)
            }
        } else if let Some(cur) = physical_cursor_pos() {
            PointF::new(cur.x as f32, cur.y as f32)
        } else if let Some(recent) = self.pointer.last_virtual_point {
            recent
        } else {
            PointF::new(200.0, 200.0)
        };

        self.sync_pointer_display_metrics(PointI::new(
            start_pt.x.round() as i32,
            start_pt.y.round() as i32,
        ));
        self.pointer.trajectory.snap_to(start_pt, now);
        self.pointer.hidden = false;
        let _ = self.render_pointer(now);
        show_topmost_noactivate(self.pointer.hwnd, &mut self.pointer.visible);
    }

    fn move_pointer(
        &mut self,
        point: PointI,
        clicked: bool,
        immediate: bool,
        cue: PointerCue,
        target_size: f32,
        virtual_only: bool,
    ) -> u32 {
        self.pointer.virtual_cursor_mode = virtual_only;
        if self.pointer.hidden {
            self.wake_pointer(Some(point), virtual_only);
        }
        if self.pointer.hidden {
            return 0;
        }
        self.sync_pointer_display_metrics(point);
        self.pointer.overlay_alpha = 255;
        let now = self.now_ms();
        if !virtual_only && !self.pointer.trajectory.is_in_flight(now) {
            if let Some(real_cur) = physical_cursor_pos() {
                self.pointer
                    .trajectory
                    .snap_to(PointF::new(real_cur.x as f32, real_cur.y as f32), now);
            }
        }
        self.pointer.drive_os_cursor = !virtual_only && is_interactive_desktop();
        let target_f = PointF::new(point.x as f32, point.y as f32);
        self.pointer.last_virtual_point = Some(target_f);
        self.pointer.last_active_ms = now;
        let resolved_cue = if cue != PointerCue::None {
            cue
        } else if clicked {
            PointerCue::Click
        } else {
            PointerCue::None
        };

        let glide_ms = self.pointer.trajectory.retarget(
            target_f,
            now,
            immediate,
            target_size,
            self.pointer.rendered_scale,
            virtual_only,
        );

        if glide_ms == 0 {
            self.sync_os_cursor(point.x, point.y, true);
            self.pointer.drive_os_cursor = false;
            if resolved_cue != PointerCue::None {
                self.pointer.active_cue = resolved_cue;
                self.pointer.cue_at_ms = now;
                self.frame_clock.wake();
            } else {
                let _ = self.render_pointer(now);
            }
            show_topmost_noactivate(self.pointer.hwnd, &mut self.pointer.visible);
            return 0;
        }

        let action_wait_ms = self.pointer.trajectory.close_enough_wait_ms();
        if resolved_cue != PointerCue::None {
            self.pointer.active_cue = resolved_cue;
            self.pointer.cue_at_ms = now + (action_wait_ms as f64);
        }
        show_topmost_noactivate(self.pointer.hwnd, &mut self.pointer.visible);
        self.frame_clock.wake();
        action_wait_ms
    }

    fn sync_os_cursor(&mut self, x: i32, y: i32, force: bool) {
        let safety = SafetyController::global();
        if !self.pointer.drive_os_cursor || !safety.is_active() || safety.is_paused() {
            return;
        }
        if !force && x == self.pointer.last_os_x && y == self.pointer.last_os_y {
            return;
        }
        self.pointer.last_os_x = x;
        self.pointer.last_os_y = y;
        let _ = set_physical_cursor_pos(x, y);
    }

    fn render_pointer(&mut self, now: f64) -> AgyResult<()> {
        let sample = self.pointer.trajectory.sample(now);
        let p = sample.position;
        let ix = p.x.round() as i32;
        let iy = p.y.round() as i32;

        if self.pointer.drive_os_cursor {
            if self.pointer.trajectory.is_in_flight(now) {
                self.sync_os_cursor(ix, iy, false);
            } else {
                let tx = self.pointer.trajectory.target.x.round() as i32;
                let ty = self.pointer.trajectory.target.y.round() as i32;
                self.sync_os_cursor(tx, ty, true);
                self.pointer.drive_os_cursor = false;
            }
        }

        let fx = p.x - (ix as f32);
        let fy = p.y - (iy as f32);
        let left = ix - POINTER_INSET;
        let top = iy - POINTER_INSET;

        let mut local_clip: Option<RectI> = None;
        if self.pointer.virtual_cursor_mode {
            if self.browser_anchor_hwnd.0.is_null() {
                self.rest_pointer();
                self.rest_highlight();
                return Ok(());
            }
            let guard =
                cursor_guard_rect_for_point(PointI::new(ix, iy), self.pointer.viewport_clip);
            if !is_browser_cursor_rect_unobscured(
                guard,
                self.browser_anchor_hwnd,
                &self.shared_hwnds,
            ) {
                self.rest_pointer();
                self.rest_highlight();
                return Ok(());
            }
            if let Some(cr) = self.pointer.viewport_clip {
                if !cr.is_empty() {
                    if !cr.contains_point(ix, iy) {
                        self.rest_pointer();
                        return Ok(());
                    }
                    let lc =
                        RectI::from_xywh(cr.left - left, cr.top - top, cr.width(), cr.height());
                    let side = POINTER_SIDE as i32;
                    if lc.left > 0 || lc.top > 0 || lc.right < side || lc.bottom < side {
                        local_clip = Some(lc);
                    }
                }
            }
        }

        let cue_elapsed = if self.pointer.cue_at_ms > 0.0
            && now >= self.pointer.cue_at_ms
            && (now - self.pointer.cue_at_ms) < CUE_DURATION_MS
            && self.pointer.active_cue != PointerCue::None
        {
            Some(now - self.pointer.cue_at_ms)
        } else {
            None
        };
        let draw_arrow = self.pointer.virtual_cursor_mode || !is_interactive_desktop();

        paint_pointer_frame(
            &mut self.pointer.canvas,
            &self.pointer.aura,
            (fx, fy),
            self.pointer.rendered_scale,
            draw_arrow,
            self.pointer.active_cue,
            cue_elapsed,
            local_clip,
        );
        self.pointer.surface.upload(&self.pointer.canvas)?;
        self.pointer
            .surface
            .present(self.pointer.hwnd, left, top, self.pointer.overlay_alpha)?;

        if self.pointer.last_frame_ms > 0.0 && (now - self.pointer.last_frame_ms) < 100.0 {
            self.pointer
                .intervals
                .push_back(now - self.pointer.last_frame_ms);
            if self.pointer.intervals.len() > 240 {
                self.pointer.intervals.pop_front();
            }
        }
        self.pointer.last_frame_ms = now;
        self.pointer.frames += 1;
        Ok(())
    }

    fn flash_highlight(&mut self, bounds: RectI, virtual_mode: bool) {
        if self.custom.enabled || bounds.is_empty() {
            self.rest_highlight();
            return;
        }
        let vs = virtual_screen_bounds();
        let limit_rect = if virtual_mode {
            if let Some(vc) = self.highlight.viewport_clip {
                if !vc.is_empty() {
                    vc.intersect(&vs)
                } else {
                    vs
                }
            } else {
                vs
            }
        } else {
            vs
        };
        let clamped = bounds.intersect(&limit_rect);
        if clamped.width() <= 2 || clamped.height() <= 2 {
            self.rest_highlight();
            return;
        }
        self.highlight.hold_ms = if virtual_mode {
            VIRTUAL_HOLD_MS
        } else {
            DESKTOP_HOLD_MS
        };
        let same_box = !self.highlight.hidden
            && self.highlight.target_bounds == clamped
            && self.highlight.surface.is_some();
        self.highlight.target_bounds = clamped;
        self.highlight.started_at_ms = self.now_ms();

        let w = (clamped.width() + HIGHLIGHT_PAD * 2).clamp(8, 2400) as u32;
        let h = (clamped.height() + HIGHLIGHT_PAD * 2).clamp(8, 1600) as u32;
        if !same_box {
            if self
                .highlight
                .surface
                .as_ref()
                .is_none_or(|s| s.width != w || s.height != h)
            {
                let Ok(surf) = LayeredSurface::new(w, h) else {
                    self.rest_highlight();
                    return;
                };
                self.highlight.surface = Some(surf);
                self.highlight.canvas = Some(PremultipliedBgraCanvas::new(w, h));
            }
            if let (Some(canvas), Some(surf)) = (
                self.highlight.canvas.as_mut(),
                self.highlight.surface.as_mut(),
            ) {
                paint_highlight_frame_into(canvas, 1.0);
                if surf.upload(canvas).is_err() {
                    self.rest_highlight();
                    return;
                }
            }
        }
        self.highlight.hidden = false;
        self.highlight.last_alpha = HIGHLIGHT_STEADY_ALPHA;
        if let Some(surf) = self.highlight.surface.as_ref() {
            if surf
                .present(
                    self.highlight.hwnd,
                    clamped.left - HIGHLIGHT_PAD,
                    clamped.top - HIGHLIGHT_PAD,
                    HIGHLIGHT_STEADY_ALPHA,
                )
                .is_err()
            {
                self.rest_highlight();
                return;
            }
        }
        show_topmost_noactivate(self.highlight.hwnd, &mut self.highlight.visible);
        if self.pointer.visible {
            show_topmost_noactivate(self.pointer.hwnd, &mut self.pointer.visible);
        }
        self.frame_clock.wake();
    }

    fn render_custom_overlay(&mut self, now: f64) -> bool {
        if !self.custom.enabled || self.custom.suspended {
            hide_window(self.custom.hwnd, &mut self.custom.visible);
            return false;
        }
        let vs = virtual_screen_bounds();
        let uw = vs.width().max(1) as u32;
        let uh = vs.height().max(1) as u32;
        if self.custom.surface.is_none() || self.custom.drawn_bounds != vs {
            let Ok(surf) = LayeredSurface::new(uw, uh) else {
                return false;
            };
            self.custom.surface = Some(surf);
            self.custom.canvas = Some(PremultipliedBgraCanvas::new(uw, uh));
            self.custom.drawn_bounds = vs;
        }
        let (Some(canvas), Some(surf)) =
            (self.custom.canvas.as_mut(), self.custom.surface.as_mut())
        else {
            return false;
        };
        canvas.clear();
        let mut still_animating = false;

        for marker in self.custom.markers.values() {
            if !marker.profile.enabled {
                continue;
            }
            let c = &marker.profile;
            let p_screen = marker.motion.position(now, c.bow, c.overshoot, c.tremor);
            if (now - marker.motion.moved_at_ms) < marker.motion.duration_ms + 32.0 {
                still_animating = true;
            }
            let px = p_screen.x - (vs.left as f32);
            let py = p_screen.y - (vs.top as f32);
            let s = c.size as f32;

            let accent = ColorArgb::parse_hex_rgb(&c.accent).unwrap_or(PresentationTheme::EDGE);
            let rim = ColorArgb::parse_hex_rgb(&c.rim).unwrap_or(PresentationTheme::ICE);
            let fill = ColorArgb::parse_hex_rgb(&c.fill).unwrap_or(PresentationTheme::INK);

            if let Some(hl_at) = marker.highlighted_at_ms {
                if (now - hl_at) < (c.dwell_ms as f64) {
                    still_animating = true;
                    if c.highlight && !marker.highlight_rect.is_empty() {
                        let local_hl = RectI::from_xywh(
                            marker.highlight_rect.left - vs.left,
                            marker.highlight_rect.top - vs.top,
                            marker.highlight_rect.width(),
                            marker.highlight_rect.height(),
                        );
                        canvas.stroke_rounded_rect(local_hl, 2.0, 3.0, accent);
                    }
                    if c.caret {
                        if let Some(caret) = marker.caret_rect {
                            if ((now as u64) / 450).is_multiple_of(2) {
                                let local_c = RectI::from_xywh(
                                    caret.left - vs.left,
                                    caret.top - vs.top,
                                    caret.width().max(2),
                                    caret.height().max(2),
                                );
                                canvas.stroke_rounded_rect(local_c, 0.0, 2.0, accent);
                            }
                        }
                    }
                }
            }

            if c.ripple {
                if let Some(pulse_at) = marker.pulse_at_ms {
                    let dt = now - pulse_at;
                    if (0.0..500.0).contains(&dt) {
                        still_animating = true;
                        let radius = s * (0.6 + (dt as f32) / 350.0);
                        canvas.stroke_circle(px, py, radius, 3.0, accent);
                    } else if now < pulse_at {
                        still_animating = true;
                    }
                }
            }

            let custom_img = if marker.pressable && c.pointer_png.is_some() {
                c.pointer_png
                    .as_ref()
                    .map(|img| (img, c.pointer_hotspot_x, c.pointer_hotspot_y))
            } else {
                c.png.as_ref().map(|img| (img, c.hotspot_x, c.hotspot_y))
            };

            if let Some((img, hx, hy)) = custom_img {
                canvas.blit_raw_scaled(
                    img,
                    (px.round() as i32) - hx,
                    (py.round() as i32) - hy,
                    c.size,
                    c.size,
                );
            } else if c.style == "arrow" {
                let pts = [
                    PointF::new(px, py),
                    PointF::new(px + s * 0.22, py + s),
                    PointF::new(px + s * 0.45, py + s * 0.58),
                    PointF::new(px + s, py + s * 0.45),
                ];
                canvas.fill_and_stroke_polygon(&pts, fill, rim, 2.0);
                canvas.stroke_polyline(&[pts[1], pts[2]], 3.0, accent);
            } else if c.style == "crosshair" {
                canvas.stroke_polyline(
                    &[PointF::new(px - s * 0.5, py), PointF::new(px + s * 0.5, py)],
                    3.0,
                    accent,
                );
                canvas.stroke_polyline(
                    &[PointF::new(px, py - s * 0.5), PointF::new(px, py + s * 0.5)],
                    3.0,
                    accent,
                );
            } else {
                if c.style == "dot" {
                    canvas.fill_circle(px, py, s * 0.5, fill);
                }
                canvas.stroke_circle(px, py, s * 0.5, 3.0, accent);
            }

            if c.labels && !c.label.is_empty() {
                let label_text: String = c
                    .label
                    .split_whitespace()
                    .take(c.max_words)
                    .collect::<Vec<_>>()
                    .join(" ");
                if !label_text.is_empty() {
                    let lw = ((label_text.chars().count() as i32) * 8 + 16).clamp(36, 260);
                    let lh = 22;
                    let lx = (px.round() as i32) + c.size + 6;
                    let ly = (py.round() as i32) + 6;
                    let pill = RectI::from_xywh(lx, ly, lw, lh);
                    canvas.fill_rounded_rect_gradient(pill, 4.0, fill, fill);
                    draw_text_mask_aligned(
                        canvas,
                        pill.inflate(-6, 0),
                        &label_text,
                        12,
                        false,
                        rim,
                        false,
                    );
                }
            }
        }

        if surf.upload(canvas).is_ok()
            && surf.present(self.custom.hwnd, vs.left, vs.top, 255).is_ok()
        {
            show_topmost_noactivate(self.custom.hwnd, &mut self.custom.visible);
        }
        still_animating
    }

    fn on_high_res_frame(&mut self) {
        let safety = SafetyController::global();
        if safety.is_paused() {
            self.rest_all();
            return;
        }
        let now = self.now_ms();
        let mut keep_ticking = false;

        // 1. Custom profile overlay animation
        if self.custom.enabled && !self.custom.suspended && self.render_custom_overlay(now) {
            keep_ticking = true;
        }

        // 2. Pointer 180..240 Hz glide & cue animation
        if !self.pointer.hidden && !self.custom.enabled {
            if self.pointer.virtual_cursor_mode && !self.can_render_browser_overlay() {
                self.rest_pointer();
            } else {
                if self.render_pointer(now).is_err() {
                    safety.trigger_stop("escape");
                    self.rest_all();
                    return;
                }
                let motion_live = self.pointer.trajectory.is_in_flight(now);
                let cue_live = self.pointer.cue_at_ms > 0.0
                    && (now - self.pointer.cue_at_ms) < CUE_DURATION_MS;
                if motion_live || cue_live {
                    keep_ticking = true;
                }
            }
        }

        // 3. Highlight box hold & fade animation
        if !self.highlight.hidden && !self.custom.enabled && safety.is_active() {
            if self.highlight.viewport_clip.is_some() && !self.can_render_browser_overlay() {
                self.rest_highlight();
            } else {
                let elapsed = now - self.highlight.started_at_ms;
                if elapsed < self.highlight.hold_ms {
                    keep_ticking = true;
                } else {
                    let fade_elapsed = elapsed - self.highlight.hold_ms;
                    if fade_elapsed >= HIGHLIGHT_FADE_MS {
                        self.rest_highlight();
                    } else {
                        keep_ticking = true;
                        let alpha = ((HIGHLIGHT_STEADY_ALPHA as f64)
                            * (1.0 - fade_elapsed / HIGHLIGHT_FADE_MS).powf(1.35))
                        .round()
                        .clamp(1.0, HIGHLIGHT_STEADY_ALPHA as f64)
                            as u8;
                        if alpha != self.highlight.last_alpha {
                            self.highlight.last_alpha = alpha;
                            if let Some(surf) = self.highlight.surface.as_ref() {
                                let tb = self.highlight.target_bounds;
                                let _ = surf.present(
                                    self.highlight.hwnd,
                                    tb.left - HIGHLIGHT_PAD,
                                    tb.top - HIGHLIGHT_PAD,
                                    alpha,
                                );
                            }
                        }
                    }
                }
            }
        }

        if !keep_ticking {
            self.frame_clock.rest();
        }
        self.sync_shared_visibility();
    }

    fn on_housekeeping_tick(&mut self) {
        let safety = SafetyController::global();
        if safety.is_paused() {
            self.rest_all();
            return;
        }
        let now = self.now_ms();
        if safety.is_active() {
            self.fade_started_ms = None;
            if safety.is_screen_chrome_suppressed() {
                hide_window(self.border.hwnd, &mut self.border.visible);
                hide_window(self.banner.hwnd, &mut self.banner.visible);
                if !self.can_render_browser_overlay() {
                    self.rest_pointer();
                    self.rest_highlight();
                    self.sync_shared_visibility();
                    return;
                }
                if !self.browser_anchor_hwnd.0.is_null()
                    && (now - self.last_browser_rect_check_ms) >= 16.0
                {
                    self.last_browser_rect_check_ms = now;
                    // If the user switched to an unrelated personal tab inside the bound Chrome window,
                    // hide immediately (stripping `(N) ` notification badges so live SPA badge updates never blink).
                    if let Some(expected_title) = self.browser_title.as_deref() {
                        let live_win_title = window_title(self.browser_anchor_hwnd);
                        if !live_win_title.is_empty()
                            && !browser_window_title_matches_tab(&live_win_title, expected_title)
                        {
                            self.browser_tab_visible = false;
                            self.rest_pointer();
                            self.rest_highlight();
                            self.sync_shared_visibility();
                            return;
                        }
                    }
                    if let Some(live_rect) = try_get_render_rect(self.browser_anchor_hwnd) {
                        if live_rect != self.browser_viewport_rect {
                            self.browser_viewport_rect = live_rect;
                            self.pointer.viewport_clip = Some(live_rect);
                            self.highlight.viewport_clip = Some(live_rect);
                        }
                    }
                    if self.pointer.visible && !self.pointer.hidden {
                        let pos = self.pointer.trajectory.sample(now).position;
                        let tip = PointI::new(pos.x.round() as i32, pos.y.round() as i32);
                        if !self.browser_viewport_rect.is_empty()
                            && !self.browser_viewport_rect.contains_point(tip.x, tip.y)
                        {
                            self.rest_pointer();
                            self.rest_highlight();
                            self.sync_shared_visibility();
                            return;
                        }
                        let guard =
                            cursor_guard_rect_for_point(tip, Some(self.browser_viewport_rect));
                        if !is_browser_cursor_rect_unobscured(
                            guard,
                            self.browser_anchor_hwnd,
                            &self.shared_hwnds,
                        ) {
                            self.rest_pointer();
                            self.rest_highlight();
                            self.sync_shared_visibility();
                            return;
                        }
                    }
                    if self.highlight.visible
                        && !self.highlight.hidden
                        && !is_browser_cursor_rect_unobscured(
                            self.highlight.target_bounds,
                            self.browser_anchor_hwnd,
                            &self.shared_hwnds,
                        )
                    {
                        self.rest_highlight();
                    }
                }
                self.sync_shared_visibility();
                return;
            }

            let vs = virtual_screen_bounds();
            if self.border.drawn_bounds != vs || !self.border.visible {
                let _ = self.wake_border();
            } else if self.border.current_alpha != 255 {
                self.set_border_alpha(255);
            }
            self.sync_shared_visibility();
            return;
        }

        // Inactive: smooth 110ms fade-out if anything is currently visible
        let anything_visible = self.border.visible
            || self.banner.visible
            || self.pointer.visible
            || self.highlight.visible
            || self.custom.visible;
        if !anything_visible {
            self.fade_started_ms = None;
            return;
        }

        let fade_start = *self.fade_started_ms.get_or_insert(now);
        let elapsed = now - fade_start;
        if elapsed >= (FADE_OUT_MS as f64) {
            self.rest_all();
            self.transient_banner = None;
            return;
        }
        let alpha = (255.0 * (1.0 - elapsed / (FADE_OUT_MS as f64)))
            .round()
            .clamp(1.0, 254.0) as u8;
        self.set_border_alpha(alpha);
        self.set_banner_alpha(alpha);
        if !self.pointer.hidden && self.pointer.visible && self.pointer.overlay_alpha != alpha {
            self.pointer.overlay_alpha = alpha;
            let _ = self.render_pointer(now);
        }
        self.sync_shared_visibility();
    }

    fn pointer_metrics_json(&self) -> Value {
        let mut sorted: Vec<f64> = self.pointer.intervals.iter().copied().collect();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let median = if sorted.is_empty() {
            Value::Null
        } else {
            json!((sorted[sorted.len() / 2] * 100.0).round() / 100.0)
        };
        let p95 = if sorted.is_empty() {
            Value::Null
        } else {
            let idx = (((sorted.len() - 1) as f64) * 0.95) as usize;
            json!((sorted[idx] * 100.0).round() / 100.0)
        };
        let now = self.now_ms();
        json!({
            "renderer": if self.pointer.virtual_cursor_mode {
                "virtual browser pointer + 112x112 premultiplied-alpha surface (OS mouse untouched)"
            } else {
                "hardware OS cursor + 112x112 premultiplied-alpha aura/cue surface"
            },
            "drives_os_cursor": !self.pointer.virtual_cursor_mode,
            "cursor_mode": if self.pointer.virtual_cursor_mode { "browser_virtual" } else { "desktop_os_cursor" },
            "thread": "dedicated presentation STA",
            "pointer_fill": "#111111",
            "pointer_outline": "#F7FCFF",
            "pointer_accent": PresentationTheme::EDGE_HEX,
            "upload_width": POINTER_SIDE,
            "upload_height": POINTER_SIDE,
            "uploaded_frames": self.pointer.frames,
            "motion_active": self.pointer.trajectory.is_in_flight(now),
            "display_hz": self.pointer.current_display_hz,
            "target_hz": self.frame_clock.target_hz(),
            "high_resolution_clock": self.frame_clock.high_resolution,
            "sample_count": sorted.len(),
            "median_submit_interval_ms": median,
            "p95_submit_interval_ms": p95,
            "note": "Submission timing only; not measured display FPS. RAM counters."
        })
    }

    fn handle_command(&mut self, cmd: GuiCommand) -> bool {
        match cmd {
            GuiCommand::WakeSession {
                caption,
                virtual_cursor,
                reply,
            } => {
                let res = (|| -> AgyResult<()> {
                    SafetyController::global().check()?;
                    self.fade_started_ms = None;
                    if let Some(c) = caption {
                        let t = c.trim();
                        if !t.is_empty() {
                            self.transient_banner = Some(t.to_string());
                        }
                    }
                    if virtual_cursor {
                        hide_window(self.border.hwnd, &mut self.border.visible);
                        hide_window(self.banner.hwnd, &mut self.banner.visible);
                    } else {
                        self.clear_browser_binding();
                        self.pointer.viewport_clip = None;
                        self.highlight.viewport_clip = None;
                        self.wake_border()?;
                        let mon = self.resolve_initial_banner_monitor();
                        self.show_banner(255, Some(mon))?;
                    }
                    self.pointer.virtual_cursor_mode = virtual_cursor;
                    if virtual_cursor {
                        self.pointer.drive_os_cursor = false;
                    }
                    self.wake_pointer(None, virtual_cursor);
                    self.custom.suspended = false;
                    if self.custom.enabled {
                        let now = self.now_ms();
                        let _ = self.render_custom_overlay(now);
                    }
                    self.restack_z_order();
                    self.sync_shared_visibility();
                    Ok(())
                })();
                let _ = reply.send(res);
            }
            GuiCommand::EndTask { reply } => {
                self.clear_browser_binding();
                self.transient_banner = None;
                if SafetyController::global().owners_count() == 0 {
                    self.rest_all();
                }
                let _ = reply.send(());
            }
            GuiCommand::ForceRestAll => {
                self.rest_all();
            }
            GuiCommand::SetBanner { text, pinned } => {
                let norm = text.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
                let changed = if pinned {
                    if self.pinned_banner != norm {
                        self.pinned_banner = norm;
                        true
                    } else {
                        false
                    }
                } else if self.transient_banner != norm {
                    self.transient_banner = norm;
                    self.pinned_banner.is_none()
                } else {
                    false
                };
                let safety = SafetyController::global();
                if changed
                    && safety.is_active()
                    && !safety.is_screen_chrome_suppressed()
                    && self.banner.visible
                {
                    let mon = self.active_banner_monitor;
                    let _ = self.show_banner(255, mon);
                }
            }
            GuiCommand::FocusMonitor { point } => {
                let mon = get_display_metrics_for_point(point).bounds;
                self.active_banner_ms = self.now_ms();
                if self.active_banner_monitor != Some(mon) {
                    self.active_banner_monitor = Some(mon);
                    let safety = SafetyController::global();
                    if safety.is_active()
                        && !safety.is_screen_chrome_suppressed()
                        && self.banner.visible
                    {
                        let _ = self.show_banner(255, Some(mon));
                    }
                }
            }
            GuiCommand::BindBrowserViewport {
                hwnd,
                render_rect,
                tab_id,
                tab_visible,
                tab_title,
            } => {
                self.browser_anchor_hwnd = hwnd_from_isize(hwnd);
                self.browser_viewport_rect = render_rect;
                if let Some(tid) = tab_id.filter(|s| !s.trim().is_empty()) {
                    self.browser_tab_id = Some(tid);
                }
                self.browser_title = tab_title
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                self.browser_tab_visible = tab_visible;
                self.last_browser_cue_ms = self.now_ms();
                if !tab_visible {
                    self.rest_pointer();
                    self.rest_highlight();
                } else {
                    self.pointer.viewport_clip = Some(render_rect);
                    self.highlight.viewport_clip = Some(render_rect);
                }
                self.sync_shared_visibility();
            }
            GuiCommand::SetBrowserTabVisibility { tab_id, visible } => {
                if let (Some(req_id), Some(cur_id)) = (
                    tab_id.as_deref().filter(|s| !s.trim().is_empty()),
                    self.browser_tab_id.as_deref(),
                ) {
                    if req_id != cur_id {
                        return false;
                    }
                }
                self.browser_tab_visible = visible;
                if !visible {
                    self.rest_pointer();
                    self.rest_highlight();
                    self.sync_shared_visibility();
                }
            }
            GuiCommand::Approach {
                bounds,
                point,
                pulse,
                pressable,
                caption,
                immediate,
                cue,
                virtual_cursor,
                reply,
            } => {
                let safety = SafetyController::global();
                if !safety.is_active() {
                    let _ = reply.send(0);
                    return false;
                }
                if let Some(cap) = caption {
                    let norm = Some(cap.trim().to_string()).filter(|s| !s.is_empty());
                    if self.transient_banner != norm {
                        self.transient_banner = norm;
                        if self.pinned_banner.is_none()
                            && !safety.is_screen_chrome_suppressed()
                            && self.banner.visible
                        {
                            let mon = self.active_banner_monitor;
                            let _ = self.show_banner(255, mon);
                        }
                    }
                }

                let target_pt =
                    point.or_else(|| bounds.filter(|b| !b.is_empty()).map(|b| b.center()));
                if let Some(fp) = target_pt {
                    let mon = get_display_metrics_for_point(fp).bounds;
                    self.active_banner_ms = self.now_ms();
                    if self.active_banner_monitor != Some(mon) {
                        self.active_banner_monitor = Some(mon);
                        if !safety.is_screen_chrome_suppressed() && self.banner.visible {
                            let _ = self.show_banner(255, Some(mon));
                        }
                    }
                }

                if self.custom.enabled {
                    let now = self.now_ms();
                    let agent_key = self.custom.active_agent.clone();
                    if let Some(marker) = self.custom.markers.get_mut(&agent_key) {
                        if marker.profile.enabled {
                            if let Some(b) = bounds.filter(|r| !r.is_empty()) {
                                marker.highlight_rect = b;
                                marker.highlighted_at_ms = Some(now);
                                marker.caret_rect = None;
                                marker.pressable = pressable;
                            }
                            if let Some(tp) = target_pt {
                                let range = marker
                                    .profile
                                    .travel_min_ms
                                    .zip(marker.profile.travel_max_ms);
                                if immediate {
                                    marker.motion.from = PointF::new(tp.x as f32, tp.y as f32);
                                    marker.motion.target = marker.motion.from;
                                    marker.motion.duration_ms = 0.0;
                                    marker.motion.moved_at_ms = now;
                                } else {
                                    marker.motion.move_to(
                                        PointF::new(tp.x as f32, tp.y as f32),
                                        now,
                                        marker.profile.travel_ms,
                                        range,
                                        marker.profile.motion_seed,
                                        marker.profile.bow,
                                        marker.profile.overshoot,
                                        marker.profile.tremor,
                                    );
                                }
                                if pulse {
                                    marker.pulse_at_ms = Some(now + marker.motion.duration_ms);
                                }
                            }
                            let wait_ms = if marker.profile.pause_ms > 0 {
                                ((marker.motion.duration_ms * 0.80).ceil() as u32)
                                    .saturating_add(marker.profile.pause_ms as u32)
                            } else {
                                0
                            };
                            let _ = self.render_custom_overlay(now);
                            self.frame_clock.wake();
                            self.sync_shared_visibility();
                            let _ = reply.send(wait_ms);
                            return false;
                        }
                    }
                    let _ = reply.send(0);
                    return false;
                }

                let target_size = bounds
                    .filter(|b| !b.is_empty())
                    .map(|b| b.width().min(b.height()) as f32)
                    .unwrap_or(28.0);
                let glide_ms = if let Some(pt) = target_pt {
                    self.move_pointer(pt, pulse, immediate, cue, target_size, virtual_cursor)
                } else {
                    0
                };
                if let Some(rect) = bounds.filter(|b| !b.is_empty()) {
                    if !virtual_cursor || self.can_render_browser_overlay() {
                        self.flash_highlight(rect, virtual_cursor);
                    }
                }
                self.sync_shared_visibility();
                let _ = reply.send(glide_ms);
            }
            GuiCommand::MovePointerOnly {
                point,
                pulse,
                immediate,
                handoff,
            } => {
                // The visual glide may still be decelerating. Finish it without
                // allowing another frame to reposition the OS cursor during input.
                if handoff.is_some() {
                    self.pointer.drive_os_cursor = false;
                }
                if SafetyController::global().is_active() {
                    if self.custom.enabled {
                        let now = self.now_ms();
                        let agent_key = self.custom.active_agent.clone();
                        if let Some(marker) = self.custom.markers.get_mut(&agent_key) {
                            if marker.profile.enabled {
                                let tf = PointF::new(point.x as f32, point.y as f32);
                                if immediate {
                                    marker.motion.from = tf;
                                    marker.motion.target = tf;
                                    marker.motion.duration_ms = 0.0;
                                    marker.motion.moved_at_ms = now;
                                } else {
                                    let range = marker
                                        .profile
                                        .travel_min_ms
                                        .zip(marker.profile.travel_max_ms);
                                    marker.motion.move_to(
                                        tf,
                                        now,
                                        marker.profile.travel_ms,
                                        range,
                                        marker.profile.motion_seed,
                                        marker.profile.bow,
                                        marker.profile.overshoot,
                                        marker.profile.tremor,
                                    );
                                }
                                if pulse {
                                    marker.pulse_at_ms = Some(now + marker.motion.duration_ms);
                                }
                            }
                        }
                        let _ = self.render_custom_overlay(now);
                        self.frame_clock.wake();
                    } else if handoff.is_some() {
                        let now = self.now_ms();
                        self.pointer
                            .trajectory
                            .snap_to(PointF::new(point.x as f32, point.y as f32), now);
                        self.pointer.active_cue = PointerCue::Click;
                        self.pointer.cue_at_ms = now;
                        self.frame_clock.wake();
                    } else {
                        let _ = self.move_pointer(
                            point,
                            pulse,
                            immediate,
                            PointerCue::None,
                            28.0,
                            false,
                        );
                    }
                    self.sync_shared_visibility();
                }
                if let Some(ready) = handoff {
                    let _ = ready.send(());
                }
            }
            GuiCommand::TriggerCue { cue } => {
                if SafetyController::global().is_active()
                    && !self.custom.enabled
                    && !self.pointer.hidden
                    && cue != PointerCue::None
                {
                    self.pointer.active_cue = cue;
                    self.pointer.cue_at_ms = self.now_ms();
                    self.frame_clock.wake();
                }
            }
            GuiCommand::FlashHighlight {
                bounds,
                virtual_cursor,
            } => {
                if SafetyController::global().is_active() && !self.custom.enabled {
                    self.flash_highlight(bounds, virtual_cursor);
                    self.sync_shared_visibility();
                }
            }
            GuiCommand::UpdateCaret { caret } => {
                if self.custom.enabled {
                    let now = self.now_ms();
                    let agent_key = self.custom.active_agent.clone();
                    if let Some(marker) = self.custom.markers.get_mut(&agent_key) {
                        marker.caret_rect = caret;
                        if caret.is_some() {
                            marker.highlighted_at_ms = Some(now);
                        }
                    }
                    let _ = self.render_custom_overlay(now);
                    self.frame_clock.wake();
                }
            }
            GuiCommand::SetCustomProfiles {
                profiles,
                active_agent,
                reply,
            } => {
                self.custom.active_agent = active_agent;
                self.custom.enabled = profiles.values().any(|p| p.enabled);
                self.custom.markers.retain(|k, _| profiles.contains_key(k));
                let cur = physical_cursor_pos().unwrap_or(PointI::new(200, 200));
                let cur_f = PointF::new(cur.x as f32, cur.y as f32);
                for (name, prof) in profiles {
                    if let Some(existing) = self.custom.markers.get_mut(&name) {
                        existing.profile = prof;
                    } else {
                        let motion = CustomCursorMotion {
                            from: cur_f,
                            target: cur_f,
                            ..Default::default()
                        };
                        self.custom.markers.insert(
                            name,
                            CustomMarkerRuntime {
                                profile: prof,
                                motion,
                                pulse_at_ms: None,
                                highlighted_at_ms: None,
                                highlight_rect: RectI::default(),
                                caret_rect: None,
                                pressable: false,
                            },
                        );
                    }
                }
                if self.custom.enabled {
                    self.rest_pointer();
                    self.rest_highlight();
                    if !self.custom.suspended {
                        let now = self.now_ms();
                        let _ = self.render_custom_overlay(now);
                    }
                } else {
                    hide_window(self.custom.hwnd, &mut self.custom.visible);
                    if SafetyController::global().is_active() {
                        let virt = SafetyController::global().is_screen_chrome_suppressed();
                        self.wake_pointer(None, virt);
                    }
                }
                self.sync_shared_visibility();
                let _ = reply.send(());
            }
            GuiCommand::SelectAgent { agent } => {
                self.custom.active_agent = agent;
            }
            GuiCommand::QueryMetrics { reply } => {
                let metrics = json!({
                    "border_paints": self.border.paints,
                    "pointer": self.pointer_metrics_json()
                });
                let _ = reply.send(metrics);
            }
            GuiCommand::QueryCustomRenderState { reply } => {
                let now = self.now_ms();
                let (caret_opt, rem_pause) = if self.custom.enabled {
                    if let Some(m) = self.custom.markers.get(&self.custom.active_agent) {
                        let c = m.caret_rect.map(|r| {
                            json!({
                                "x": r.left,
                                "y": r.top,
                                "width": r.width(),
                                "height": r.height()
                            })
                        });
                        let rem = if m.profile.enabled && m.profile.pause_ms > 0 {
                            let in_flight_rem = (m.motion.duration_ms
                                - (now - m.motion.moved_at_ms))
                                .max(0.0) as i32;
                            in_flight_rem + m.profile.pause_ms
                        } else {
                            0
                        };
                        (c, rem)
                    } else {
                        (None, 0)
                    }
                } else {
                    (None, 0)
                };
                let mut state = serde_json::Map::new();
                state.insert(
                    "rendered".to_string(),
                    json!(self.custom.enabled && self.custom.visible),
                );
                if let Some(caret) = caret_opt {
                    state.insert("caret".to_string(), caret);
                }
                let _ = reply.send((Value::Object(state), rem_pause));
            }
            GuiCommand::Shutdown { reply } => {
                self.rest_all();
                let _ = reply.send(());
                return true;
            }
        }
        false
    }
}

impl Drop for GuiThreadState {
    fn drop(&mut self) {
        self.frame_clock.rest();
        // SAFETY: Destroys all 5 owned layered windows on the GUI thread that created them.
        unsafe {
            for hwnd in [
                self.highlight.hwnd,
                self.pointer.hwnd,
                self.banner.hwnd,
                self.border.hwnd,
                self.custom.hwnd,
            ] {
                if !hwnd.0.is_null() {
                    let _ = DestroyWindow(hwnd);
                }
            }
        }
        self.shared_hwnds.border.store(0, Ordering::Release);
        self.shared_hwnds.banner.store(0, Ordering::Release);
        self.shared_hwnds.pointer.store(0, Ordering::Release);
        self.shared_hwnds.highlight.store(0, Ordering::Release);
        self.shared_hwnds.custom.store(0, Ordering::Release);
        self.shared_hwnds
            .border_visible
            .store(false, Ordering::Release);
        self.shared_hwnds
            .pointer_visible
            .store(false, Ordering::Release);
        self.shared_hwnds
            .custom_visible
            .store(false, Ordering::Release);
    }
}

// --- Browser Window & Chrome RenderWidgetHostHWND Locator ---

struct BrowserWindowSearch {
    target_pid: u32,
    browser_hint: Option<String>,
    title_hint: Option<String>,
    win_bounds: Option<RectI>,
    foreground: HWND,
    shared_hwnds: Arc<OverlayHwndTable>,
    best_hwnd: HWND,
    best_score: i32,
}

pub(crate) fn process_exe_basename_lower(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    // SAFETY: Queries Win32 image path using `PROCESS_QUERY_LIMITED_INFORMATION` and closes the handle immediately.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 520];
        let mut len = buf.len() as u32;
        let ok =
            QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
                .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
        let base = full.rsplit(['\\', '/']).next().unwrap_or(&full).trim();
        if base.is_empty() {
            None
        } else {
            Some(base.to_ascii_lowercase())
        }
    }
}

/// Ensures `Chrome_WidgetWin_1` belongs to an actual web browser (`chrome.exe` / `msedge.exe`),
/// NEVER an Electron/Chromium desktop app (`Antigravity.exe`, `Code.exe`, `cockpit-tools.exe`, `Docker Desktop.exe`, etc.).
pub(crate) fn is_matching_browser_process(pid: u32, browser_hint: Option<&str>) -> bool {
    let Some(exe) = process_exe_basename_lower(pid) else {
        return false;
    };
    match browser_hint.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "chrome" => exe == "chrome.exe",
        "edge" => exe == "msedge.exe",
        _ => matches!(exe.as_str(), "chrome.exe" | "msedge.exe" | "brave.exe"),
    }
}

fn strip_leading_notification_badge(s: &str) -> &str {
    let t = s.trim();
    if let Some(rest) = t.strip_prefix('(') {
        if let Some((inside, after)) = rest.split_once(')') {
            if !inside.is_empty()
                && inside.len() <= 10
                && inside
                    .chars()
                    .all(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | '+'))
            {
                return after.trim_start();
            }
        }
    }
    t
}

fn normalize_browser_window_title(win_title: &str) -> String {
    let mut s = win_title.trim();
    for suffix in [
        " - Google Chrome",
        " - Microsoft\u{200b} Edge",
        " - Microsoft Edge",
        " - Brave",
    ] {
        if let Some(stripped) = s.strip_suffix(suffix) {
            s = stripped.trim();
            break;
        }
    }
    if let Some(idx) = s.find(" and ") {
        if s[idx..].contains(" more page") {
            s = s[..idx].trim();
        }
    }
    strip_leading_notification_badge(s).to_lowercase()
}

/// Compares Chrome's live Win32 window title (`"<Active Tab> - Google Chrome"`) against a tab's `document.title`,
/// tolerating `(1) ` notification badge changes and long-title truncation while rejecting unrelated tabs/profiles.
pub(crate) fn browser_window_title_matches_tab(win_title: &str, tab_title_hint: &str) -> bool {
    let clean_tab = strip_leading_notification_badge(tab_title_hint)
        .trim()
        .to_lowercase();
    if clean_tab.is_empty() {
        return true;
    }
    let clean_win = normalize_browser_window_title(win_title);
    if clean_win.is_empty() {
        return false;
    }
    if clean_win.contains(&clean_tab) || clean_tab.contains(&clean_win) {
        return true;
    }
    let win_prefix: String = clean_win.chars().take(16).collect();
    let tab_prefix: String = clean_tab.chars().take(16).collect();
    win_prefix.chars().count() >= 8 && win_prefix == tab_prefix
}

unsafe extern "system" fn enum_browser_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` points to stack-local `BrowserWindowSearch` for synchronous `EnumWindows`.
    let ctx = unsafe { &mut *(lparam.0 as *mut BrowserWindowSearch) };
    if ctx.shared_hwnds.owns(hwnd_to_isize(hwnd))
        || !is_window_visible(hwnd)
        || is_window_minimized(hwnd)
        || is_window_cloaked(hwnd)
    {
        return BOOL(1);
    }
    if window_class_name(hwnd) != "Chrome_WidgetWin_1" {
        return BOOL(1);
    }
    let Some(rect) = window_rect(hwnd) else {
        return BOOL(1);
    };
    if rect.width() < 120 || rect.height() < 120 {
        return BOOL(1);
    }
    let pid = window_pid(hwnd);
    if ctx.target_pid > 0 {
        if pid != ctx.target_pid {
            return BOOL(1);
        }
    } else if !is_matching_browser_process(pid, ctx.browser_hint.as_deref()) {
        return BOOL(1);
    }

    let win_title = window_title(hwnd);
    let mut title_matched = false;
    if let Some(hint) = ctx.title_hint.as_deref() {
        if !hint.trim().is_empty() {
            if browser_window_title_matches_tab(&win_title, hint) {
                title_matched = true;
            } else if ctx.target_pid == 0 {
                // In attached/existing Chrome mode, if a Chrome window's active tab title does NOT match
                // our tab's live `document.title` (e.g. user switched tabs to Zalo/Gmail or opened a 2nd Chrome profile),
                // never bind the virtual cursor to that Chrome window!
                return BOOL(1);
            }
        }
    }

    let mut score = 0i32;
    if ctx.target_pid > 0 && pid == ctx.target_pid {
        score += 1000;
    }
    if title_matched {
        score += 900;
    }
    if hwnd == ctx.foreground {
        score += 200;
    }
    if let Some(wb) = ctx.win_bounds {
        let scale = get_display_metrics_for_rect(rect).scale;
        let dist = (rect.left - wb.left).abs()
            + (rect.top - wb.top).abs()
            + (rect.width() - wb.width()).abs()
            + (rect.height() - wb.height()).abs();
        let scaled_dist = (rect.left - ((wb.left as f32) * scale).round() as i32).abs()
            + (rect.top - ((wb.top as f32) * scale).round() as i32).abs()
            + (rect.width() - ((wb.width() as f32) * scale).round() as i32).abs()
            + (rect.height() - ((wb.height() as f32) * scale).round() as i32).abs();
        let err = dist.min(scaled_dist);
        if err < 80 {
            score += 600 - err * 4;
        } else if err < 240 {
            score += 200 - err / 2;
        }
    }

    if score > ctx.best_score {
        ctx.best_score = score;
        ctx.best_hwnd = hwnd;
    }
    BOOL(1)
}

unsafe extern "system" fn enum_render_child_proc(child: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` points to stack-local `(HWND, RectI, i32)` tuple during `EnumChildWindows`.
    let best = unsafe { &mut *(lparam.0 as *mut (HWND, RectI, i32)) };
    if !is_window_visible(child) {
        return BOOL(1);
    }
    if window_class_name(child) != "Chrome_RenderWidgetHostHWND" {
        return BOOL(1);
    }
    let Some(r) = window_rect(child) else {
        return BOOL(1);
    };
    if r.width() <= 40 || r.height() <= 40 {
        return BOOL(1);
    }
    let area = r.width() * r.height();
    if area > best.2 {
        *best = (child, r, area);
    }
    BOOL(1)
}

fn try_get_render_rect(browser_hwnd: HWND) -> Option<RectI> {
    let mut best: (HWND, RectI, i32) = (HWND::default(), RectI::default(), 0);
    // SAFETY: `best` lives on stack across synchronous `EnumChildWindows`.
    unsafe {
        let _ = EnumChildWindows(
            browser_hwnd,
            Some(enum_render_child_proc),
            LPARAM(&mut best as *mut (HWND, RectI, i32) as isize),
        );
    }
    if best.2 > 0 {
        return Some(best.1);
    }
    let win = window_rect(browser_hwnd)?;
    if win.width() <= 40 || win.height() <= 40 {
        return None;
    }
    let scale = get_display_metrics_for_rect(win).scale;
    let border = (8.0 * scale).round() as i32;
    let top_chrome = (88.0 * scale).round() as i32;
    Some(RectI::from_xywh(
        win.left + border,
        win.top + top_chrome,
        40.max(win.width() - border * 2),
        40.max(win.height() - top_chrome - border),
    ))
}

fn cursor_guard_rect_for_point(pt: PointI, clip: Option<RectI>) -> RectI {
    let raw = RectI::from_xywh(pt.x - 18, pt.y - 18, 46, 50);
    if let Some(c) = clip {
        if !c.is_empty() {
            let inter = raw.intersect(&c);
            if !inter.is_empty() {
                return inter;
            }
        }
    }
    RectI::from_xywh(pt.x - 2, pt.y - 2, 5, 5)
}

#[inline]
fn is_owned_popup_of_browser_anchor(cur: HWND, anchor_hwnd: HWND, ex_style: u32) -> bool {
    if cur.0.is_null() || anchor_hwnd.0.is_null() {
        return false;
    }
    if cur == anchor_hwnd {
        return true;
    }
    // 1. Direct Win32 owned popup/dropdown of `anchor_hwnd`
    if unsafe { GetWindow(cur, GW_OWNER) }.ok() == Some(anchor_hwnd) {
        return true;
    }
    // 2. Small transient toolwindow tooltip/status-bubble belonging to the browser PID
    //    (NEVER another normal `Chrome_WidgetWin_1` browser profile window, which lacks `WS_EX_TOOLWINDOW`).
    if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
        let anchor_pid = window_pid(anchor_hwnd);
        if anchor_pid != 0 && window_pid(cur) == anchor_pid {
            if let Some(r) = window_rect(cur) {
                if r.width() <= 640 && r.height() <= 200 {
                    return true;
                }
            }
        }
    }
    false
}

/// Walks Win32 Z-order top-to-bottom (`GetTopWindow` -> `GW_HWNDNEXT`) skipping our own 5 overlay HWNDs,
/// avoiding the `WindowFromPoint` + `HTTRANSPARENT` same-thread trap. Returns `true` iff `browser_hwnd`
/// is visible and NO foreign or sibling browser window above `browser_hwnd` intersects `guard_rect`.
pub(crate) fn is_browser_cursor_rect_unobscured(
    guard_rect: RectI,
    browser_hwnd: HWND,
    shared_hwnds: &OverlayHwndTable,
) -> bool {
    if browser_hwnd.0.is_null()
        || !is_valid_window(browser_hwnd)
        || !is_window_visible(browser_hwnd)
        || is_window_minimized(browser_hwnd)
        || is_window_cloaked(browser_hwnd)
    {
        return false;
    }
    if guard_rect.is_empty() {
        return false;
    }

    // SAFETY: Standard Win32 Z-order traversal (`GetTopWindow` / `GetWindow(GW_HWNDNEXT)`).
    unsafe {
        let mut cur = GetTopWindow(None).unwrap_or_default();
        let mut steps = 0usize;
        while !cur.0.is_null() && steps < 512 {
            steps += 1;
            if cur == browser_hwnd {
                return true;
            }
            let cur_raw = hwnd_to_isize(cur);
            if !shared_hwnds.owns(cur_raw)
                && is_window_visible(cur)
                && !is_window_minimized(cur)
                && !is_window_cloaked(cur)
            {
                let ex_style = GetWindowLongW(cur, GWL_EXSTYLE) as u32;
                let is_clickthrough_hud =
                    (ex_style & WS_EX_LAYERED.0) != 0 && (ex_style & WS_EX_TRANSPARENT.0) != 0;
                if !is_clickthrough_hud && !is_owned_popup_of_browser_anchor(cur, browser_hwnd, ex_style)
                {
                    let cls = window_class_name(cur);
                    if !matches!(cls.as_str(), "Progman" | "WorkerW") {
                        if let Some(r) = extended_frame_bounds(cur) {
                            if !r.intersect(&guard_rect).is_empty() {
                                return false;
                            }
                        }
                    }
                }
            }
            cur = GetWindow(cur, GW_HWNDNEXT).unwrap_or_default();
        }
    }
    false
}

fn promote_window_top_non_activating(hwnd: HWND) {
    // SAFETY: Temporarily promotes `hwnd` above sibling windows without moving, resizing, or stealing focus.
    unsafe {
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        let _ = SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags);
        let _ = SetWindowPos(hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, flags);
    }
}

// --- Public Thread-Safe `OverlayController` ---

struct GuiDispatcherHandle {
    thread_id: u32,
    tx: mpsc::Sender<GuiCommand>,
    join: Option<JoinHandle<()>>,
}

struct CachedBrowserLookup {
    hwnd: isize,
    checked_at: Instant,
}

pub struct OverlayController {
    shared_hwnds: Arc<OverlayHwndTable>,
    dispatcher: Mutex<Option<GuiDispatcherHandle>>,
    leases: Mutex<HashSet<String>>,
    browser_cache: Mutex<Option<CachedBrowserLookup>>,
    cursor_profiles: Mutex<HashMap<String, CursorProfile>>,
    cursor_state: Mutex<(String, bool)>, // (active_agent, require_agent / multi_agent)
}

impl Default for OverlayController {
    fn default() -> Self {
        Self::new()
    }
}

impl OverlayController {
    pub fn new() -> Self {
        let shared_hwnds = Arc::new(OverlayHwndTable::default());
        Self {
            shared_hwnds,
            dispatcher: Mutex::new(None),
            leases: Mutex::new(HashSet::new()),
            browser_cache: Mutex::new(None),
            cursor_profiles: Mutex::new(HashMap::new()),
            cursor_state: Mutex::new(("default".to_string(), false)),
        }
    }

    #[inline]
    pub fn shared_hwnds(&self) -> &Arc<OverlayHwndTable> {
        &self.shared_hwnds
    }

    #[inline]
    pub fn owns_window(&self, hwnd: isize) -> bool {
        self.shared_hwnds.owns(hwnd)
    }

    fn is_gui_started(&self) -> bool {
        self.dispatcher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    fn ensure_dispatcher(&self) -> AgyResult<(u32, mpsc::Sender<GuiCommand>)> {
        let mut guard = self.dispatcher.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(d) = guard.as_ref() {
            if d.join.as_ref().is_some_and(|j| !j.is_finished()) {
                return Ok((d.thread_id, d.tx.clone()));
            }
        }

        let (tx, rx) = mpsc::channel::<GuiCommand>();
        let ready = Arc::new((Mutex::new(None::<AgyResult<u32>>), Condvar::new()));
        let ready_clone = Arc::clone(&ready);
        let shared_hwnds = Arc::clone(&self.shared_hwnds);

        let join = thread::Builder::new()
            .name("AGY presentation STA".to_string())
            .spawn(move || {
                // SAFETY: Initializes STA COM on dedicated presentation thread, creates message queue,
                // owns all 5 layered overlay windows, and uninitializes COM on exit.
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                    let tid = GetCurrentThreadId();
                    let mut dummy = MSG::default();
                    let _ = PeekMessageW(&mut dummy, None, 0, 0, PM_NOREMOVE);

                    let frame_queued = Arc::new(AtomicBool::new(false));
                    let mut gui_state =
                        match GuiThreadState::new(tid, Arc::clone(&frame_queued), shared_hwnds) {
                            Ok(s) => {
                                let (lock, cv) = &*ready_clone;
                                if let Ok(mut st) = lock.lock() {
                                    *st = Some(Ok(tid));
                                    cv.notify_all();
                                }
                                s
                            }
                            Err(e) => {
                                let (lock, cv) = &*ready_clone;
                                if let Ok(mut st) = lock.lock() {
                                    *st = Some(Err(e));
                                    cv.notify_all();
                                }
                                CoUninitialize();
                                return;
                            }
                        };

                    // Register stop listener so pressing ESC immediately hides overlays on the GUI thread.
                    SafetyController::global().add_stop_listener(Arc::new(move |_| {
                        let _ = PostThreadMessageW(tid, WM_PRESENTATION_CMD, WPARAM(1), LPARAM(0));
                    }));

                    let mut msg = MSG::default();
                    'pump: while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                        if msg.message == WM_QUIT {
                            break;
                        }
                        if msg.message == WM_PRESENTATION_CMD && msg.wParam.0 == 1 {
                            gui_state.rest_all();
                        }
                        while let Ok(cmd) = rx.try_recv() {
                            if gui_state.handle_command(cmd) {
                                break 'pump;
                            }
                        }
                        if msg.message == WM_PRESENTATION_FRAME {
                            frame_queued.store(false, Ordering::Release);
                            gui_state.on_high_res_frame();
                            continue;
                        }
                        if msg.message == WM_TIMER && msg.wParam.0 == HOUSEKEEPING_TIMER_ID {
                            gui_state.on_housekeeping_tick();
                            continue;
                        }
                        let _ = TranslateMessage(&msg);
                        let _ = DispatchMessageW(&msg);
                    }

                    drop(gui_state);
                    CoUninitialize();
                }
            })
            .map_err(|e| {
                AgyError::new(
                    "PRESENTATION_UNAVAILABLE",
                    format!("Presentation thread could not start: {e}"),
                )
            })?;

        let (lock, cv) = &*ready;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + Duration::from_millis(3000);
        while st.is_none() {
            let now = Instant::now();
            if now >= deadline {
                return Err(AgyError::new(
                    "PRESENTATION_UNAVAILABLE",
                    "Presentation thread could not start. No desktop action was started.",
                ));
            }
            let (next_st, _) = cv
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            st = next_st;
        }
        let thread_id = st.take().ok_or_else(|| {
            AgyError::new(
                "PRESENTATION_UNAVAILABLE",
                "Presentation thread could not start. No desktop action was started.",
            )
        })??;
        *guard = Some(GuiDispatcherHandle {
            thread_id,
            tx: tx.clone(),
            join: Some(join),
        });
        Ok((thread_id, tx))
    }

    fn post_cmd(&self, cmd: GuiCommand) -> AgyResult<()> {
        let (tid, tx) = self.ensure_dispatcher()?;
        tx.send(cmd).map_err(|_| {
            AgyError::new(
                "PRESENTATION_UNAVAILABLE",
                "Presentation thread has closed.",
            )
        })?;
        // SAFETY: Wakes the dedicated presentation thread's `GetMessageW` loop.
        unsafe {
            let _ = PostThreadMessageW(tid, WM_PRESENTATION_CMD, WPARAM(0), LPARAM(0));
        }
        Ok(())
    }

    fn post_cmd_if_started(&self, cmd: GuiCommand) {
        let maybe = {
            let guard = self.dispatcher.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().map(|d| (d.thread_id, d.tx.clone()))
        };
        if let Some((tid, tx)) = maybe {
            if tx.send(cmd).is_ok() {
                // SAFETY: Wakes the dedicated presentation thread's `GetMessageW` loop.
                unsafe {
                    let _ = PostThreadMessageW(tid, WM_PRESENTATION_CMD, WPARAM(0), LPARAM(0));
                }
            }
        }
    }

    pub fn begin_lease(&self, caption: Option<String>, virtual_cursor: bool) -> AgyResult<String> {
        let safety = SafetyController::global();
        safety.check()?;
        {
            let leases = self.leases.lock().unwrap_or_else(|e| e.into_inner());
            if leases.len() >= 8 {
                return Err(AgyError::new(
                    "INPUT_BUSY",
                    "Too many active presentation leases.",
                ));
            }
        }
        safety.begin_owner(virtual_cursor)?;
        let (reply_tx, reply_rx) = mpsc::channel();
        if let Err(e) = self.post_cmd(GuiCommand::WakeSession {
            caption,
            virtual_cursor,
            reply: reply_tx,
        }) {
            safety.end_owner();
            return Err(e);
        }
        match reply_rx.recv_timeout(Duration::from_millis(3000)) {
            Ok(Ok(())) => {
                let token = Uuid::new_v4().simple().to_string();
                self.leases
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(token.clone());
                Ok(token)
            }
            Ok(Err(e)) => {
                safety.end_owner();
                Err(e)
            }
            Err(_) => {
                safety.end_owner();
                Err(AgyError::new(
                    "PRESENTATION_UNAVAILABLE",
                    "Timed out waiting for presentation surface wake.",
                ))
            }
        }
    }

    pub fn end_lease(&self, token: &str) -> AgyResult<()> {
        let removed = self
            .leases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(token);
        if !removed {
            return Err(AgyError::invalid_argument("Unknown presentation lease."));
        }
        SafetyController::global().end_owner();
        // Wake GUI thread so housekeeping can start idle fade if 0 owners remain.
        let maybe_tid = self
            .dispatcher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|d| d.thread_id);
        if let Some(tid) = maybe_tid {
            // SAFETY: Posts a no-op wakeup message to trigger housekeeping check.
            unsafe {
                let _ = PostThreadMessageW(tid, WM_PRESENTATION_CMD, WPARAM(0), LPARAM(0));
            }
        }
        Ok(())
    }

    pub fn status_json(&self) -> Value {
        let safety = SafetyController::global();
        let paused = safety.is_paused();
        let border_rendered = self.shared_hwnds.border_visible.load(Ordering::Acquire)
            && self.shared_hwnds.border.load(Ordering::Acquire) != 0;
        let pointer_visible = self.shared_hwnds.pointer_visible.load(Ordering::Acquire);

        let presentation = if self.is_gui_started() {
            let (tx, rx) = mpsc::channel();
            self.post_cmd_if_started(GuiCommand::QueryMetrics { reply: tx });
            rx.recv_timeout(Duration::from_millis(400))
                .ok()
                .filter(|v| !v.is_null())
        } else {
            None
        };

        let mut out = serde_json::Map::new();
        out.insert("paused".to_string(), json!(paused));
        if paused {
            let reason = safety.stop_reason_str().unwrap_or("escape");
            out.insert("stop_reason".to_string(), json!(reason));
        }
        out.insert("active".to_string(), json!(safety.is_active()));
        out.insert("armed".to_string(), json!(safety.is_armed()));
        out.insert(
            "flow_latched".to_string(),
            json!(safety.is_flow_sustained()),
        );
        out.insert("task_active".to_string(), json!(safety.is_task_active()));
        out.insert("rendered".to_string(), json!(border_rendered));
        out.insert(
            "screen_border_suppressed".to_string(),
            json!(safety.is_screen_chrome_suppressed()),
        );
        out.insert("pointer_visible".to_string(), json!(pointer_visible));
        out.insert("border".to_string(), json!(PresentationTheme::EDGE_HEX));
        out.insert("escape_to_stop".to_string(), json!(true));
        out.insert(
            "physical_mouse_takeover".to_string(),
            json!(safety.is_mouse_hook_active()),
        );
        out.insert("idle_hide_ms".to_string(), json!(IDLE_HIDE_MS));
        out.insert("flow_hold_ms".to_string(), json!(FLOW_HOLD_MS));
        out.insert(
            "visibility_policy".to_string(),
            json!("continuous across active flow until control_end or Escape; pure read-only tasks stay hidden"),
        );
        out.insert(
            "scope".to_string(),
            json!("current interactive user; RAM only"),
        );
        out.insert(
            "resume_requires".to_string(),
            json!("new explicit user instruction"),
        );
        if let Some(pres) = presentation {
            out.insert("presentation".to_string(), pres);
        }
        Value::Object(out)
    }

    pub fn control_operation(&self, operation: &str, args: &Value) -> AgyResult<Value> {
        let safety = SafetyController::global();
        match operation {
            "control_status" => Ok(self.status_json()),
            "control_start" => {
                if args.get("label").is_some() {
                    let label = json_str(args, "label", 160)?.map(str::to_string);
                    self.post_cmd_if_started(GuiCommand::SetBanner {
                        text: label.clone(),
                        pinned: true,
                    });
                    if !self.is_gui_started() && label.is_some() {
                        let _ = self.post_cmd(GuiCommand::SetBanner {
                            text: label,
                            pinned: true,
                        });
                    }
                }
                safety.start_task()?;
                Ok(self.status_json())
            }
            "control_end" => {
                safety.end_task();
                self.leases
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
                while safety.owners_count() > 0 {
                    safety.end_owner();
                }
                if self.is_gui_started() {
                    self.post_cmd_if_started(GuiCommand::SetBanner {
                        text: None,
                        pinned: true,
                    });
                    let (tx, rx) = mpsc::channel();
                    self.post_cmd_if_started(GuiCommand::EndTask { reply: tx });
                    let _ = rx.recv_timeout(Duration::from_millis(500));
                }
                Ok(self.status_json())
            }
            "control_stop" => {
                let reason = json_str(args, "reason", 64)?.unwrap_or("api");
                safety.trigger_stop(reason);
                self.leases
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
                while safety.owners_count() > 0 {
                    safety.end_owner();
                }
                self.post_cmd_if_started(GuiCommand::ForceRestAll);
                Ok(self.status_json())
            }
            "control_resume" => {
                safety.resume();
                Ok(self.status_json())
            }
            "cursor_status" | "cursor_config" | "cursor_remove" => {
                self.cursor_operation(operation, args)
            }
            _ => Err(AgyError::invalid_argument(format!(
                "Unknown control operation '{operation}'."
            ))),
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Preserves explicit multi-parameter Win32 action signature"
    )]
    pub fn approach(
        &self,
        bounds: Option<RectI>,
        point: Option<PointI>,
        pulse: bool,
        pressable: bool,
        caret: bool,
        caption: Option<String>,
        immediate: bool,
        wait_glide: bool,
        cue: PointerCue,
        virtual_cursor: bool,
    ) -> AgyResult<bool> {
        let safety = SafetyController::global();
        if !safety.is_active() {
            return Ok(false);
        }
        let (tx, rx) = mpsc::channel();
        let _ = caret;
        self.post_cmd(GuiCommand::Approach {
            bounds,
            point,
            pulse,
            pressable,
            caption,
            immediate,
            cue,
            virtual_cursor,
            reply: tx,
        })?;
        let glide_ms = rx.recv_timeout(Duration::from_millis(1500)).unwrap_or(0);
        if wait_glide && glide_ms > 0 {
            let wait_ms = if virtual_cursor {
                glide_ms.min(18.max(((glide_ms as f64) * 0.65).ceil() as u32))
            } else {
                glide_ms + 2
            };
            safety.delay(wait_ms)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn find_browser_window(&self, args: &Value) -> AgyResult<HWND> {
        let target_pid = json_i32(args, "pid", 0, 0, i32::MAX)? as u32;
        let browser_hint = json_str(args, "browser", 32)?.map(str::to_string);
        let title_hint = json_str(args, "title", 300)?.map(str::to_string);
        let has_win_bounds =
            args.get("window_width").is_some() && args.get("window_height").is_some();
        let win_bounds = if has_win_bounds {
            let wx = json_i32(args, "window_x", 0, -32768, 32767)?;
            let wy = json_i32(args, "window_y", 0, -32768, 32767)?;
            let ww = json_i32(args, "window_width", 0, 0, 32768)?;
            let wh = json_i32(args, "window_height", 0, 0, 32768)?;
            if ww > 0 && wh > 0 {
                Some(RectI::from_xywh(wx, wy, ww, wh))
            } else {
                None
            }
        } else {
            None
        };

        if let Ok(guard) = self.browser_cache.lock() {
            if let Some(cached) = guard.as_ref() {
                let h = hwnd_from_isize(cached.hwnd);
                if !h.0.is_null()
                    && cached.checked_at.elapsed() < Duration::from_millis(250)
                    && is_valid_window(h)
                    && is_window_visible(h)
                    && !is_window_minimized(h)
                    && !is_window_cloaked(h)
                {
                    let h_pid = window_pid(h);
                    let proc_ok = if target_pid > 0 {
                        h_pid == target_pid
                    } else {
                        is_matching_browser_process(h_pid, browser_hint.as_deref())
                    };
                    let title_ok = if target_pid == 0 {
                        match title_hint.as_deref() {
                            Some(hint) if !hint.trim().is_empty() => {
                                browser_window_title_matches_tab(&window_title(h), hint)
                            }
                            _ => true,
                        }
                    } else {
                        true
                    };
                    if proc_ok && title_ok {
                        if let Some(cr) = window_rect(h) {
                            if cr.width() >= 120 && cr.height() >= 120 {
                                if target_pid > 0 {
                                    return Ok(h);
                                } else if let Some(wb) = win_bounds {
                                    let scale = get_display_metrics_for_rect(cr).scale;
                                    let dist = (cr.left - wb.left).abs()
                                        + (cr.top - wb.top).abs()
                                        + (cr.width() - wb.width()).abs()
                                        + (cr.height() - wb.height()).abs();
                                    let sdist =
                                        (cr.left - ((wb.left as f32) * scale).round() as i32).abs()
                                            + (cr.top - ((wb.top as f32) * scale).round() as i32)
                                                .abs()
                                            + (cr.width()
                                                - ((wb.width() as f32) * scale).round() as i32)
                                                .abs()
                                            + (cr.height()
                                                - ((wb.height() as f32) * scale).round() as i32)
                                                .abs();
                                    if dist.min(sdist) < 80 {
                                        return Ok(h);
                                    }
                                } else {
                                    return Ok(h);
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut search = BrowserWindowSearch {
            target_pid,
            browser_hint,
            title_hint,
            win_bounds,
            foreground: foreground_window(),
            shared_hwnds: Arc::clone(&self.shared_hwnds),
            best_hwnd: HWND::default(),
            best_score: i32::MIN,
        };
        // SAFETY: `search` lives on stack across synchronous `EnumWindows`.
        unsafe {
            let _ = EnumWindows(
                Some(enum_browser_windows_proc),
                LPARAM(&mut search as *mut BrowserWindowSearch as isize),
            );
        }
        if !search.best_hwnd.0.is_null() {
            if let Ok(mut guard) = self.browser_cache.lock() {
                *guard = Some(CachedBrowserLookup {
                    hwnd: hwnd_to_isize(search.best_hwnd),
                    checked_at: Instant::now(),
                });
            }
        }
        Ok(search.best_hwnd)
    }

    pub fn presentation_request(&self, args: &Value) -> AgyResult<Value> {
        if !args.is_object() {
            return Err(AgyError::invalid_argument("Invalid presentation request."));
        }
        let op = json_str(args, "operation", 64)?.unwrap_or("");
        let safety = SafetyController::global();

        match op {
            "owns_window" => {
                let raw = args.get("hwnd").and_then(Value::as_i64).unwrap_or(0) as isize;
                Ok(json!({ "owned": self.owns_window(raw) }))
            }
            "begin" => {
                ensure_interactive_desktop()?;
                safety.check()?;
                let virtual_cursor = json_bool(args, "virtual_cursor", true)?;
                let label = json_str(args, "label", 160)?.map(str::to_string);
                let token = self.begin_lease(label, virtual_cursor)?;
                Ok(json!({ "token": token }))
            }
            "begin_desktop" => {
                ensure_interactive_desktop()?;
                safety.check()?;
                let label = json_str(args, "label", 160)?.map(str::to_string);
                let token = self.begin_lease(label, false)?;
                Ok(json!({ "token": token }))
            }
            "end" | "end_desktop" => {
                let token = json_str(args, "token", 120)?.unwrap_or("");
                self.end_lease(token)?;
                Ok(json!({ "released": true }))
            }
            "tab_visibility" => {
                let tab_id = json_str(args, "tab_id", 160)?.map(str::to_string);
                let is_visible = json_bool(args, "visible", true)?;
                self.post_cmd_if_started(GuiCommand::SetBrowserTabVisibility {
                    tab_id,
                    visible: is_visible,
                });
                Ok(json!({ "ok": true, "tab_visible": is_visible }))
            }
            "promote_window" => {
                if !is_interactive_desktop() {
                    return Ok(json!({ "promoted": false }));
                }
                let hwnd = self.find_browser_window(args)?;
                if hwnd.0.is_null() || is_window_minimized(hwnd) || is_window_cloaked(hwnd) {
                    return Ok(json!({ "promoted": false }));
                }
                promote_window_top_non_activating(hwnd);
                Ok(json!({ "promoted": true }))
            }
            "cue" => {
                if !is_interactive_desktop() || !safety.is_active() {
                    return Ok(json!({ "cued": false }));
                }
                safety.check()?;
                let tab_id = json_str(args, "tab_id", 160)?.map(str::to_string);
                let tab_visible = json_bool(args, "tab_visible", true)?;
                if !tab_visible {
                    self.post_cmd_if_started(GuiCommand::SetBrowserTabVisibility {
                        tab_id,
                        visible: false,
                    });
                    return Ok(json!({ "cued": false, "tab_hidden": true }));
                }
                let label = json_str(args, "label", 160)?.map(str::to_string);
                let browser_hwnd = self.find_browser_window(args)?;
                if browser_hwnd.0.is_null()
                    || is_window_minimized(browser_hwnd)
                    || is_window_cloaked(browser_hwnd)
                {
                    self.post_cmd_if_started(GuiCommand::SetBrowserTabVisibility {
                        tab_id,
                        visible: false,
                    });
                    return Ok(json!({ "cued": false }));
                }
                let Some(render_rect) = try_get_render_rect(browser_hwnd) else {
                    return Ok(json!({ "cued": false }));
                };
                let cue_title = json_str(args, "title", 280)?.map(str::to_string);

                let vp_w = (json_i32(args, "viewport_width", render_rect.width(), 1, 16384)?
                    as f64)
                    .max(1.0);
                let vp_h = (json_i32(args, "viewport_height", render_rect.height(), 1, 16384)?
                    as f64)
                    .max(1.0);
                let emulated = json_bool(args, "emulated_viewport", false)?;
                let (scale_x, scale_y) = if emulated {
                    let dpi_scale = get_display_metrics_for_rect(render_rect).scale as f64;
                    let fit = dpi_scale
                        .min((render_rect.width() as f64) / vp_w)
                        .min((render_rect.height() as f64) / vp_h)
                        .max(0.25);
                    (fit, fit)
                } else {
                    (
                        (render_rect.width() as f64) / vp_w,
                        (render_rect.height() as f64) / vp_h,
                    )
                };

                let mut screen_box: Option<RectI> = None;
                if args.get("box_width").is_some() && args.get("box_height").is_some() {
                    let bx = json_i32(args, "box_x", 0, -16384, 32768)? as f64;
                    let by = json_i32(args, "box_y", 0, -16384, 32768)? as f64;
                    let bw = json_i32(args, "box_width", 0, 0, 16384)? as f64;
                    let bh = json_i32(args, "box_height", 0, 0, 16384)? as f64;
                    if bw > 0.0 && bh > 0.0 {
                        let mapped = RectI::from_xywh(
                            render_rect.left + (bx * scale_x).round() as i32,
                            render_rect.top + (by * scale_y).round() as i32,
                            4.max((bw * scale_x).round() as i32),
                            4.max((bh * scale_y).round() as i32),
                        );
                        let clipped = mapped.intersect(&render_rect);
                        if clipped.width() > 2 && clipped.height() > 2 {
                            screen_box = Some(clipped);
                        }
                    }
                }

                let screen_pt = if args.get("x").is_some() && args.get("y").is_some() {
                    let rx = json_i32(args, "x", 0, -16384, 32768)? as f64;
                    let ry = json_i32(args, "y", 0, -16384, 32768)? as f64;
                    let cx = render_rect.left + (rx * scale_x).round() as i32;
                    let cy = render_rect.top + (ry * scale_y).round() as i32;
                    Some(PointI::new(
                        cx.clamp(
                            render_rect.left + 1,
                            (render_rect.right - 2).max(render_rect.left + 1),
                        ),
                        cy.clamp(
                            render_rect.top + 1,
                            (render_rect.bottom - 2).max(render_rect.top + 1),
                        ),
                    ))
                } else {
                    screen_box.map(|sb| sb.center())
                };

                if let Some(pt) = screen_pt {
                    let guard = cursor_guard_rect_for_point(pt, Some(render_rect));
                    if !is_browser_cursor_rect_unobscured(guard, browser_hwnd, &self.shared_hwnds)
                        && json_bool(args, "promote_window", false)?
                    {
                        promote_window_top_non_activating(browser_hwnd);
                    }
                    if !is_browser_cursor_rect_unobscured(guard, browser_hwnd, &self.shared_hwnds) {
                        self.post_cmd_if_started(GuiCommand::SetBrowserTabVisibility {
                            tab_id,
                            visible: false,
                        });
                        return Ok(json!({ "cued": false, "obscured": true }));
                    }
                    self.post_cmd(GuiCommand::BindBrowserViewport {
                        hwnd: hwnd_to_isize(browser_hwnd),
                        render_rect,
                        tab_id: tab_id.clone(),
                        tab_visible: true,
                        tab_title: cue_title,
                    })?;
                    let pulse = json_bool(args, "pulse", false)?;
                    let immediate = json_bool(args, "immediate", false)?;
                    let wait_glide = json_bool(args, "wait_glide", true)?;
                    let cue = PointerCue::from_name(json_str(args, "cue", 32)?);
                    self.approach(
                        screen_box,
                        Some(pt),
                        pulse,
                        true,
                        false,
                        label,
                        immediate,
                        wait_glide,
                        cue,
                        true,
                    )?;
                    return Ok(json!({ "cued": true }));
                }
                Ok(json!({ "cued": false }))
            }
            // --- Desktop presentation hooks for `agy-win-core` ---
            "approach" | "glide" | "highlight" => {
                if let Some(agent) = json_str(args, "agent", 80)? {
                    self.select_cursor_agent(Some(agent))?;
                }
                let bounds = parse_optional_rect(args, "bounds")?;
                let pt = if args.get("x").is_some() && args.get("y").is_some() {
                    Some(PointI::new(
                        json_i32(args, "x", 0, -32768, 32767)?,
                        json_i32(args, "y", 0, -32768, 32767)?,
                    ))
                } else {
                    None
                };
                let pulse = json_bool(args, "pulse", false)?;
                let pressable = json_bool(args, "pressable", false)?;
                let caret = json_bool(args, "caret", false)?;
                let immediate = json_bool(args, "immediate", false)?;
                let wait_glide = json_bool(args, "wait_glide", true)?;
                let virtual_cursor = json_bool(args, "virtual_cursor", false)?;
                let caption = json_str(args, "caption", 200)?
                    .or(json_str(args, "label", 200)?)
                    .map(str::to_string);
                let cue = PointerCue::from_name(json_str(args, "cue", 32)?);
                let waited = self.approach(
                    bounds,
                    pt,
                    pulse,
                    pressable,
                    caret,
                    caption,
                    immediate,
                    wait_glide,
                    cue,
                    virtual_cursor,
                )?;
                Ok(json!({ "ok": true, "waited": waited }))
            }
            "pointer" => {
                let x = json_i32(args, "x", 0, -32768, 32767)?;
                let y = json_i32(args, "y", 0, -32768, 32767)?;
                let pulse = json_bool(args, "pulse", false)?;
                let immediate = json_bool(args, "immediate", false)?;
                let wait = json_bool(args, "handoff", false)? && self.is_gui_started();
                let (handoff, ack) = if wait {
                    let (tx, rx) = mpsc::channel();
                    (Some(tx), Some(rx))
                } else {
                    (None, None)
                };
                self.post_cmd_if_started(GuiCommand::MovePointerOnly {
                    point: PointI::new(x, y),
                    pulse,
                    immediate,
                    handoff,
                });
                if let Some(ack) = ack {
                    ack.recv_timeout(Duration::from_millis(250)).map_err(|_| {
                        AgyError::new(
                            "PRESENTATION_UNAVAILABLE",
                            "Cursor handoff failed. No click was sent.",
                        )
                    })?;
                    safety.check()?;
                }
                Ok(json!({ "ok": true }))
            }
            "trigger_cue" => {
                let cue = PointerCue::from_name(json_str(args, "cue", 32)?);
                self.post_cmd_if_started(GuiCommand::TriggerCue { cue });
                Ok(json!({ "ok": true }))
            }
            "flash_highlight" => {
                if let Some(bounds) = parse_optional_rect(args, "bounds")? {
                    let virtual_cursor = json_bool(args, "virtual_cursor", false)?;
                    self.post_cmd_if_started(GuiCommand::FlashHighlight {
                        bounds,
                        virtual_cursor,
                    });
                }
                Ok(json!({ "ok": true }))
            }
            "banner" | "action_caption" => {
                let pinned = op == "banner" && json_bool(args, "pinned", true)?;
                let text = json_str(args, "label", 200)?
                    .or(json_str(args, "text", 200)?)
                    .map(str::to_string);
                self.post_cmd_if_started(GuiCommand::SetBanner { text, pinned });
                Ok(json!({ "ok": true }))
            }
            "focus_monitor" => {
                let pt = if let Some(b) = parse_optional_rect(args, "bounds")? {
                    b.center()
                } else {
                    PointI::new(
                        json_i32(args, "x", 0, -32768, 32767)?,
                        json_i32(args, "y", 0, -32768, 32767)?,
                    )
                };
                self.post_cmd_if_started(GuiCommand::FocusMonitor { point: pt });
                Ok(json!({ "ok": true }))
            }
            "caret" => {
                let caret = parse_optional_rect(args, "bounds")?;
                self.post_cmd_if_started(GuiCommand::UpdateCaret { caret });
                Ok(json!({ "ok": true }))
            }
            "select_agent" => {
                let agent = json_str(args, "agent", 80)?;
                self.select_cursor_agent(agent)?;
                Ok(json!({ "ok": true }))
            }
            _ => Err(AgyError::invalid_argument(
                "Invalid presentation operation.",
            )),
        }
    }

    pub fn select_cursor_agent(&self, requested: Option<&str>) -> AgyResult<()> {
        let mut state = self.cursor_state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(selected) = requested else {
            if state.1 {
                return Err(AgyError::new(
                    "AGENT_REQUIRED",
                    "This cursor session requires an explicit agent profile on desktop actions.",
                ));
            }
            return Ok(());
        };
        let profiles = self
            .cursor_profiles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !profiles.contains_key(selected) {
            return Err(AgyError::new(
                "AGENT_NOT_FOUND",
                "Configure this agent's cursor profile first.",
            ));
        }
        state.0 = selected.to_string();
        drop(profiles);
        drop(state);
        self.post_cmd_if_started(GuiCommand::SelectAgent {
            agent: selected.to_string(),
        });
        Ok(())
    }

    fn cursor_status_json(&self) -> Value {
        let profiles = self
            .cursor_profiles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let (active_agent, multi_agent) = self
            .cursor_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let any_enabled = profiles.values().any(|p| p.enabled);

        let renderer = if any_enabled && self.is_gui_started() {
            let (tx, rx) = mpsc::channel();
            self.post_cmd_if_started(GuiCommand::QueryCustomRenderState { reply: tx });
            rx.recv_timeout(Duration::from_millis(400))
                .map(|(v, _)| v)
                .unwrap_or_else(|_| json!({ "rendered": false }))
        } else {
            json!({ "rendered": false })
        };

        let mut sorted_keys: Vec<String> = profiles.keys().cloned().collect();
        sorted_keys.sort();
        let profiles_json: Vec<Value> = sorted_keys
            .into_iter()
            .filter_map(|k| {
                let p = profiles.get(&k)?;
                let mut entry = serde_json::Map::new();
                entry.insert("agent".to_string(), json!(k));
                entry.insert("enabled".to_string(), json!(p.enabled));
                entry.insert("style".to_string(), json!(p.style));
                entry.insert("ripple".to_string(), json!(p.ripple));
                entry.insert("highlight".to_string(), json!(p.highlight));
                entry.insert("caret".to_string(), json!(p.caret));
                entry.insert("accent".to_string(), json!(p.accent));
                entry.insert("fill".to_string(), json!(p.fill));
                entry.insert("rim".to_string(), json!(p.rim));
                entry.insert("size".to_string(), json!(p.size));
                entry.insert("label".to_string(), json!(p.label));
                entry.insert("labels".to_string(), json!(p.labels));
                entry.insert("max_words".to_string(), json!(p.max_words));
                entry.insert("travel_ms".to_string(), json!(p.travel_ms));
                if let Some(min_ms) = p.travel_min_ms {
                    entry.insert("travel_min_ms".to_string(), json!(min_ms));
                }
                if let Some(max_ms) = p.travel_max_ms {
                    entry.insert("travel_max_ms".to_string(), json!(max_ms));
                }
                entry.insert("bow".to_string(), json!(p.bow));
                entry.insert("overshoot".to_string(), json!(p.overshoot));
                entry.insert("tremor".to_string(), json!(p.tremor));
                entry.insert("motion_seed".to_string(), json!(p.motion_seed));
                entry.insert("pause_ms".to_string(), json!(p.pause_ms));
                entry.insert("pointer_png".to_string(), json!(p.pointer_png.is_some()));
                entry.insert("pointer_hotspot_x".to_string(), json!(p.pointer_hotspot_x));
                entry.insert("pointer_hotspot_y".to_string(), json!(p.pointer_hotspot_y));
                entry.insert("dwell_ms".to_string(), json!(p.dwell_ms));
                entry.insert("custom_png".to_string(), json!(p.png.is_some()));
                entry.insert("hotspot_x".to_string(), json!(p.hotspot_x));
                entry.insert("hotspot_y".to_string(), json!(p.hotspot_y));
                Some(Value::Object(entry))
            })
            .collect();

        json!({
            "renderer": renderer,
            "active_agent": active_agent,
            "multi_agent": multi_agent,
            "visible": any_enabled,
            "profiles": profiles_json,
            "scope": "current RAM session; presentation only, click-through, never takes focus",
            "caret_marker": "actual Windows GUI caret when exposed; omitted when unavailable"
        })
    }

    fn cursor_operation(&self, operation: &str, args: &Value) -> AgyResult<Value> {
        if operation == "cursor_status" {
            return Ok(self.cursor_status_json());
        }
        let default_agent = self
            .cursor_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .0
            .clone();
        let agent = json_str(args, "agent", 80)?
            .unwrap_or(&default_agent)
            .to_string();

        if operation == "cursor_remove" {
            let (next_profiles, next_active) = {
                let mut profiles = self
                    .cursor_profiles
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let mut state = self.cursor_state.lock().unwrap_or_else(|e| e.into_inner());
                profiles.remove(&agent);
                if profiles.is_empty() {
                    state.1 = false;
                }
                if state.0 == agent {
                    state.0 = profiles
                        .keys()
                        .next()
                        .cloned()
                        .unwrap_or_else(|| "default".to_string());
                }
                (profiles.clone(), state.0.clone())
            };
            if self.is_gui_started() {
                let (tx, rx) = mpsc::channel();
                self.post_cmd_if_started(GuiCommand::SetCustomProfiles {
                    profiles: next_profiles,
                    active_agent: next_active,
                    reply: tx,
                });
                let _ = rx.recv_timeout(Duration::from_millis(500));
            }
            return Ok(self.cursor_status_json());
        }

        // `cursor_config`
        let prior = {
            let profiles = self
                .cursor_profiles
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !profiles.contains_key(&agent) && profiles.len() >= 8 {
                return Err(AgyError::new(
                    "CACHE_LIMIT",
                    "Remove an old cursor profile before creating another.",
                ));
            }
            profiles
                .get(&agent)
                .cloned()
                .unwrap_or_else(|| CursorProfile::default_for_agent(&agent))
        };

        let empty_obj = json!({});
        let options = args.get("cursor").unwrap_or(&empty_obj);
        if !options.is_object() {
            return Err(AgyError::invalid_argument("cursor must be an object."));
        }

        let validate_color = |key: &str, fallback: &str| -> AgyResult<String> {
            let raw = json_str(options, key, 7)?.unwrap_or(fallback);
            if ColorArgb::parse_hex_rgb(raw).is_none() || raw.eq_ignore_ascii_case("#FF00FF") {
                return Err(AgyError::invalid_argument(
                    "Cursor colors use #RRGGBB; magenta is reserved for transparency.",
                ));
            }
            Ok(raw.to_string())
        };

        let style = json_str(options, "style", 32)?.unwrap_or(&prior.style);
        if !matches!(style, "arrow" | "ring" | "dot" | "crosshair") {
            return Err(AgyError::invalid_argument(
                "Cursor style must be arrow, ring, dot or crosshair.",
            ));
        }

        let mut travel_min = if options.get("travel_min_ms").is_some() {
            Some(json_i32(options, "travel_min_ms", 0, 0, 2000)?)
        } else {
            prior.travel_min_ms
        };
        let mut travel_max = if options.get("travel_max_ms").is_some() {
            Some(json_i32(options, "travel_max_ms", 0, 0, 2000)?)
        } else {
            prior.travel_max_ms
        };
        let travel_ms = json_i32(options, "travel_ms", prior.travel_ms, 0, 2000)?;
        if options.get("travel_ms").is_some() {
            travel_min = None;
            travel_max = None;
        }
        if travel_min.is_some() != travel_max.is_some()
            || travel_min.zip(travel_max).is_some_and(|(mn, mx)| mn > mx)
        {
            return Err(AgyError::invalid_argument(
                "Cursor travel range needs both min and max with min <= max.",
            ));
        }

        let pause_ms = json_i32(options, "pause_ms", prior.pause_ms, 0, 300)?;
        if pause_ms > 0 && travel_max.unwrap_or(travel_ms) + pause_ms > 700 {
            return Err(AgyError::invalid_argument(
                "Cursor travel plus pre-action pause cannot exceed 700 ms.",
            ));
        }

        let mut profile = CursorProfile {
            enabled: json_bool(options, "enabled", prior.enabled)?,
            style: style.to_string(),
            accent: validate_color("accent", &prior.accent)?,
            fill: validate_color("fill", &prior.fill)?,
            rim: validate_color("rim", &prior.rim)?,
            size: json_i32(options, "size", prior.size, 12, 128)?,
            label: json_str(options, "label", 160)?
                .unwrap_or(&prior.label)
                .to_string(),
            labels: json_bool(options, "labels", prior.labels)?,
            max_words: json_i32(options, "max_words", prior.max_words as i32, 1, 20)? as usize,
            ripple: json_bool(options, "ripple", prior.ripple)?,
            highlight: json_bool(options, "highlight", prior.highlight)?,
            caret: json_bool(options, "caret", prior.caret)?,
            travel_ms,
            dwell_ms: json_i32(options, "dwell_ms", prior.dwell_ms, 100, 10000)?,
            hotspot_x: json_i32(options, "hotspot_x", prior.hotspot_x, 0, 127)?,
            hotspot_y: json_i32(options, "hotspot_y", prior.hotspot_y, 0, 127)?,
            travel_min_ms: travel_min,
            travel_max_ms: travel_max,
            bow: json_f64(options, "bow", prior.bow, 0.0, 3.0)?,
            overshoot: json_f64(options, "overshoot", prior.overshoot, 0.0, 0.15)?,
            tremor: json_f64(options, "tremor", prior.tremor, 0.0, 4.0)?,
            motion_seed: json_i32(options, "motion_seed", prior.motion_seed, 0, i32::MAX)?,
            pause_ms,
            pointer_hotspot_x: json_i32(
                options,
                "pointer_hotspot_x",
                prior.pointer_hotspot_x,
                0,
                127,
            )?,
            pointer_hotspot_y: json_i32(
                options,
                "pointer_hotspot_y",
                prior.pointer_hotspot_y,
                0,
                127,
            )?,
            png: if json_bool(options, "clear_image", false)? {
                None
            } else {
                prior.png
            },
            pointer_png: if json_bool(options, "clear_pointer_image", false)? {
                None
            } else {
                prior.pointer_png
            },
        };

        if let Some(bmp) = load_cursor_png(
            json_str(args, "image_path", 2048)?,
            json_str(options, "png_base64", 60000)?,
        )? {
            profile.png = Some(Arc::new(bmp));
        }
        if let Some(bmp) = load_cursor_png(
            json_str(options, "pointer_image_path", 2048)?,
            json_str(options, "pointer_png_base64", 60000)?,
        )? {
            profile.pointer_png = Some(Arc::new(bmp));
        }

        if profile.hotspot_x >= profile.size
            || profile.hotspot_y >= profile.size
            || profile.pointer_hotspot_x >= profile.size
            || profile.pointer_hotspot_y >= profile.size
        {
            return Err(AgyError::invalid_argument(
                "Cursor hotspots must be within their displayed size.",
            ));
        }

        let next_profiles = {
            let mut profiles = self
                .cursor_profiles
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut state = self.cursor_state.lock().unwrap_or_else(|e| e.into_inner());
            profiles.insert(agent.clone(), profile);
            state.0 = agent.clone();
            state.1 = json_bool(options, "multi_agent", state.1)?;
            profiles.clone()
        };

        let any_enabled = next_profiles.values().any(|p| p.enabled);
        if any_enabled || self.is_gui_started() {
            let (tx, rx) = mpsc::channel();
            self.post_cmd(GuiCommand::SetCustomProfiles {
                profiles: next_profiles,
                active_agent: agent,
                reply: tx,
            })?;
            let _ = rx.recv_timeout(Duration::from_millis(1000));
        }

        Ok(self.cursor_status_json())
    }

    pub fn shutdown(&self) {
        let disp = {
            let mut guard = self.dispatcher.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        if let Some(mut d) = disp {
            let (tx, rx) = mpsc::channel();
            if d.tx.send(GuiCommand::Shutdown { reply: tx }).is_ok() {
                // SAFETY: Wakes the dedicated presentation thread's `GetMessageW` loop to process `Shutdown`.
                unsafe {
                    let _ =
                        PostThreadMessageW(d.thread_id, WM_PRESENTATION_CMD, WPARAM(0), LPARAM(0));
                }
                let _ = rx.recv_timeout(Duration::from_millis(1000));
            }
            if let Some(j) = d.join.take() {
                let _ = j.join();
            }
        }
    }
}

impl Drop for OverlayController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn parse_optional_rect(args: &Value, key: &str) -> AgyResult<Option<RectI>> {
    let Some(val) = args.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    if !val.is_object() {
        return Err(AgyError::invalid_argument(format!(
            "{key} must be a rectangle object."
        )));
    }
    if val.get("left").is_some() && val.get("right").is_some() {
        let l = json_i32(val, "left", 0, -32768, 32768)?;
        let t = json_i32(val, "top", 0, -32768, 32768)?;
        let r = json_i32(val, "right", 0, -32768, 32768)?;
        let b = json_i32(val, "bottom", 0, -32768, 32768)?;
        return Ok(Some(RectI::from_ltrb(l, t, r, b)));
    }
    let x = json_i32(val, "x", 0, -32768, 32768)?;
    let y = json_i32(val, "y", 0, -32768, 32768)?;
    let w = json_i32(val, "width", 0, 0, 16384)?;
    let h = json_i32(val, "height", 0, 0, 16384)?;
    Ok(Some(RectI::from_xywh(x, y, w, h)))
}

fn load_cursor_png(path: Option<&str>, encoded: Option<&str>) -> AgyResult<Option<RawBitmap>> {
    if path.is_some() && encoded.is_some() {
        return Err(AgyError::invalid_argument(
            "Choose an image path or inline PNG, not both.",
        ));
    }
    let bytes = if let Some(p) = path {
        let fp = Path::new(p);
        if !fp.is_absolute() {
            return Err(AgyError::invalid_argument(
                "Custom cursor image needs an absolute PNG path.",
            ));
        }
        let meta = fs::metadata(fp)
            .map_err(|_| AgyError::invalid_argument("Custom cursor PNG file could not be read."))?;
        if meta.len() > 2_097_152 {
            return Err(AgyError::invalid_argument(
                "Cursor PNG cannot exceed 2 MiB.",
            ));
        }
        fs::read(fp)
            .map_err(|_| AgyError::invalid_argument("Custom cursor PNG file could not be read."))?
    } else if let Some(b64) = encoded {
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|_| AgyError::invalid_argument("Inline cursor PNG is not valid base64."))?
    } else {
        return Ok(None);
    };

    if bytes.len() < 24 || bytes[..8] != [137, 80, 78, 71, 13, 10, 26, 10] {
        return Err(AgyError::invalid_argument(
            "Custom cursor needs a PNG at most 1024 by 1024 pixels.",
        ));
    }
    let bmp = RawBitmap::from_png_bytes(&bytes).map_err(|_| {
        AgyError::invalid_argument("Custom cursor needs a PNG at most 1024 by 1024 pixels.")
    })?;
    if bmp.width > 1024 || bmp.height > 1024 {
        return Err(AgyError::invalid_argument(
            "Custom cursor needs a PNG at most 1024 by 1024 pixels.",
        ));
    }
    Ok(Some(bmp))
}
