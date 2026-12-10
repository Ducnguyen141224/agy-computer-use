use agy_protocol::{AgyError, AgyResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW, MonitorFromPoint, DEVMODEW,
    ENUM_CURRENT_SETTINGS, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetClassNameW, GetCursorPos, GetForegroundWindow, GetPhysicalCursorPos,
    GetSystemMetrics, GetWindow, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindow, IsWindowVisible, SetCursorPos, SetPhysicalCursorPos, WindowFromPoint, GA_ROOT,
    GW_OWNER, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN,
};
use windows_core::PCWSTR;

#[inline]
pub fn hwnd_from_isize(raw: isize) -> HWND {
    HWND(raw as *mut c_void)
}

#[inline]
pub fn hwnd_to_isize(hwnd: HWND) -> isize {
    hwnd.0 as isize
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PointI {
    pub x: i32,
    pub y: i32,
}

impl PointI {
    #[inline]
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct PointF {
    pub x: f32,
    pub y: f32,
}

impl PointF {
    #[inline]
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RectI {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl RectI {
    #[inline]
    pub const fn from_ltrb(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    #[inline]
    pub const fn from_xywh(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            left: x,
            top: y,
            right: x.saturating_add(width),
            bottom: y.saturating_add(height),
        }
    }

    #[inline]
    pub const fn width(&self) -> i32 {
        self.right - self.left
    }

    #[inline]
    pub const fn height(&self) -> i32 {
        self.bottom - self.top
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.width() <= 0 || self.height() <= 0
    }

    #[inline]
    pub const fn center(&self) -> PointI {
        PointI {
            x: self.left + self.width() / 2,
            y: self.top + self.height() / 2,
        }
    }

    #[inline]
    pub const fn contains_point(&self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    #[inline]
    pub const fn contains_rect(&self, other: &Self) -> bool {
        !self.is_empty()
            && !other.is_empty()
            && other.left >= self.left
            && other.top >= self.top
            && other.right <= self.right
            && other.bottom <= self.bottom
    }

    #[inline]
    pub fn intersect(&self, other: &Self) -> Self {
        let left = self.left.max(other.left);
        let top = self.top.max(other.top);
        let right = self.right.min(other.right);
        let bottom = self.bottom.min(other.bottom);
        if right <= left || bottom <= top {
            Self::default()
        } else {
            Self {
                left,
                top,
                right,
                bottom,
            }
        }
    }

    #[inline]
    pub fn intersects(&self, other: &Self) -> bool {
        !self.intersect(other).is_empty()
    }

    #[inline]
    pub fn union(&self, other: &Self) -> Self {
        if self.is_empty() {
            return *other;
        }
        if other.is_empty() {
            return *self;
        }
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    #[inline]
    pub const fn inflate(&self, dx: i32, dy: i32) -> Self {
        Self {
            left: self.left - dx,
            top: self.top - dy,
            right: self.right + dx,
            bottom: self.bottom + dy,
        }
    }
}

impl From<RECT> for RectI {
    fn from(r: RECT) -> Self {
        Self {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }
}

impl From<RectI> for RECT {
    fn from(r: RectI) -> Self {
        Self {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorArgb {
    pub a: u8,
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl ColorArgb {
    #[inline]
    pub const fn argb(a: u8, r: u8, g: u8, b: u8) -> Self {
        Self { a, r, g, b }
    }

    #[inline]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { a: 255, r, g, b }
    }

    #[inline]
    pub const fn with_alpha(self, a: u8) -> Self {
        Self {
            a,
            r: self.r,
            g: self.g,
            b: self.b,
        }
    }

    #[inline]
    pub const fn to_premultiplied_bgra(self) -> [u8; 4] {
        let a = self.a as u32;
        let b = ((self.b as u32 * a + 127) / 255) as u8;
        let g = ((self.g as u32 * a + 127) / 255) as u8;
        let r = ((self.r as u32 * a + 127) / 255) as u8;
        [b, g, r, self.a]
    }

    pub fn parse_hex_rgb(hex: &str) -> Option<Self> {
        let bytes = hex.as_bytes();
        if bytes.len() != 7 || bytes[0] != b'#' {
            return None;
        }
        let r = u8::from_str_radix(&hex[1..3], 16).ok()?;
        let g = u8::from_str_radix(&hex[3..5], 16).ok()?;
        let b = u8::from_str_radix(&hex[5..7], 16).ok()?;
        Some(Self::rgb(r, g, b))
    }
}

pub struct PresentationTheme;

impl PresentationTheme {
    pub const EDGE_HEX: &'static str = "#31A8FF";
    pub const ICE_HEX: &'static str = "#F7FCFF";
    pub const DEFAULT_BANNER_CAPTION: &'static str =
        "Antigravity is using your computer  ·  ESC to cancel";

    pub const EDGE: ColorArgb = ColorArgb::rgb(49, 168, 255);
    pub const AURA: ColorArgb = ColorArgb::rgb(22, 139, 255);
    pub const INK: ColorArgb = ColorArgb::rgb(17, 17, 17);
    pub const ICE: ColorArgb = ColorArgb::rgb(247, 252, 255);
    pub const LABEL_TOP: ColorArgb = ColorArgb::rgb(8, 113, 189);
    pub const LABEL_BOTTOM: ColorArgb = ColorArgb::rgb(8, 92, 167);
    pub const AZURE_GLOW: ColorArgb = ColorArgb::rgb(48, 174, 255);
    pub const AZURE_RIM: ColorArgb = ColorArgb::rgb(118, 212, 255);
    pub const PILL_TOP: ColorArgb = ColorArgb::argb(236, 62, 168, 255);
    pub const PILL_BOTTOM: ColorArgb = ColorArgb::argb(242, 28, 132, 240);
    pub const PILL_RIM: ColorArgb = ColorArgb::argb(220, 165, 232, 255);

    pub fn action_caption(_verb: &str, _target: Option<&str>) -> &'static str {
        Self::DEFAULT_BANNER_CAPTION
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PointerCue {
    #[default]
    None,
    Click,
    ScrollUp,
    ScrollDown,
    ScrollLeft,
    ScrollRight,
    TypeKey,
}

impl PointerCue {
    pub fn from_name(name: Option<&str>) -> Self {
        match name.unwrap_or("") {
            "click" => Self::Click,
            "scroll_up" => Self::ScrollUp,
            "scroll_down" => Self::ScrollDown,
            "scroll_left" => Self::ScrollLeft,
            "scroll_right" => Self::ScrollRight,
            "type" | "key" => Self::TypeKey,
            _ => Self::None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DisplayInfo {
    pub id: String,
    pub primary: bool,
    pub bounds: RectI,
    pub work_area: RectI,
    pub hmonitor: isize,
}

#[derive(Debug, Clone, Copy)]
pub struct DisplayMetrics {
    pub bounds: RectI,
    pub scale: f32,
    pub refresh_hz: i32,
    pub target_clock_hz: i32,
}

impl Default for DisplayMetrics {
    fn default() -> Self {
        Self {
            bounds: RectI::from_xywh(0, 0, 1920, 1080),
            scale: 1.0,
            refresh_hz: 120,
            target_clock_hz: 180,
        }
    }
}

struct CachedMonitorMetrics {
    hmonitor: isize,
    checked_at: Instant,
    metrics: DisplayMetrics,
}

static METRICS_CACHE: Mutex<Option<CachedMonitorMetrics>> = Mutex::new(None);

pub fn virtual_screen_bounds() -> RectI {
    // SAFETY: `GetSystemMetrics` is a pure thread-safe Win32 query taking integer metric indices.
    unsafe {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        if w > 0 && h > 0 {
            return RectI::from_xywh(x, y, w, h);
        }
        let pw = GetSystemMetrics(SM_CXSCREEN);
        let ph = GetSystemMetrics(SM_CYSCREEN);
        if pw > 0 && ph > 0 {
            RectI::from_xywh(0, 0, pw, ph)
        } else {
            RectI::from_xywh(0, 0, 1920, 1080)
        }
    }
}

unsafe extern "system" fn enum_monitors_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _clip: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    // SAFETY: `lparam` points to the caller's stack-allocated `Vec<DisplayInfo>` during `EnumDisplayMonitors`.
    let list = unsafe { &mut *(lparam.0 as *mut Vec<DisplayInfo>) };
    let mut info = MONITORINFOEXW {
        monitorInfo: MONITORINFO {
            cbSize: size_of::<MONITORINFOEXW>() as u32,
            ..Default::default()
        },
        szDevice: [0u16; 32],
    };
    // SAFETY: `info.monitorInfo.cbSize` is initialized to `sizeof(MONITORINFOEXW)`.
    if unsafe { GetMonitorInfoW(hmonitor, &mut info.monitorInfo as *mut MONITORINFO) }.as_bool() {
        let nul = info
            .szDevice
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(info.szDevice.len());
        let id = String::from_utf16_lossy(&info.szDevice[..nul]);
        let primary = (info.monitorInfo.dwFlags & 1) != 0;
        list.push(DisplayInfo {
            id,
            primary,
            bounds: RectI::from(info.monitorInfo.rcMonitor),
            work_area: RectI::from(info.monitorInfo.rcWork),
            hmonitor: hmonitor.0 as isize,
        });
    }
    BOOL(1)
}

pub fn enumerate_displays() -> Vec<DisplayInfo> {
    let mut displays = Vec::new();
    // SAFETY: `displays` lives across the synchronous `EnumDisplayMonitors` callback invocation.
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitors_proc),
            LPARAM(&mut displays as *mut Vec<DisplayInfo> as isize),
        )
    };
    if displays.is_empty() {
        let vs = virtual_screen_bounds();
        displays.push(DisplayInfo {
            id: "\\\\.\\DISPLAY1".to_string(),
            primary: true,
            bounds: vs,
            work_area: vs,
            hmonitor: 0,
        });
    }
    displays
}

pub fn primary_display_bounds() -> RectI {
    let displays = enumerate_displays();
    displays
        .iter()
        .find(|d| d.primary)
        .or_else(|| displays.first())
        .map(|d| d.bounds)
        .unwrap_or_else(virtual_screen_bounds)
}

pub fn get_display_metrics_for_point(pt: PointI) -> DisplayMetrics {
    // SAFETY: `MonitorFromPoint` is safe for any coordinate with `MONITOR_DEFAULTTONEAREST`.
    let hmon = unsafe { MonitorFromPoint(POINT { x: pt.x, y: pt.y }, MONITOR_DEFAULTTONEAREST) };
    let hmon_raw = hmon.0 as isize;
    if hmon_raw != 0 {
        if let Ok(guard) = METRICS_CACHE.lock() {
            if let Some(cached) = guard.as_ref() {
                if cached.hmonitor == hmon_raw
                    && cached.checked_at.elapsed() < Duration::from_millis(2000)
                {
                    return cached.metrics;
                }
            }
        }
    }

    let mut bounds = primary_display_bounds();
    let mut scale = 1.0f32;
    let mut raw_hz = 120i32;

    if hmon_raw != 0 {
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        // SAFETY: `hmon` came from `MonitorFromPoint` and out pointers are valid stack locals.
        if unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.is_ok()
            && dpi_x >= 96
        {
            scale = (dpi_x as f32 / 96.0).clamp(1.0, 3.0);
        }

        let mut info = MONITORINFOEXW {
            monitorInfo: MONITORINFO {
                cbSize: size_of::<MONITORINFOEXW>() as u32,
                ..Default::default()
            },
            szDevice: [0u16; 32],
        };
        // SAFETY: `info` has valid `cbSize` for `MONITORINFOEXW`.
        if unsafe { GetMonitorInfoW(hmon, &mut info.monitorInfo as *mut MONITORINFO) }.as_bool() {
            bounds = RectI::from(info.monitorInfo.rcMonitor);
            let mut dm = DEVMODEW {
                dmSize: size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            // SAFETY: `info.szDevice` is null-terminated by `GetMonitorInfoW` and `dm.dmSize` is set.
            if unsafe {
                EnumDisplaySettingsW(
                    PCWSTR(info.szDevice.as_ptr()),
                    ENUM_CURRENT_SETTINGS,
                    &mut dm,
                )
            }
            .as_bool()
                && dm.dmDisplayFrequency > 1
            {
                raw_hz = dm.dmDisplayFrequency as i32;
            }
        }
    }

    let refresh_hz = raw_hz.clamp(60, 240);
    // Pace pointer & cues at 180..240 Hz for smooth sub-pixel high-refresh presentation.
    let target_clock_hz = refresh_hz.max(180).clamp(180, 240);
    let metrics = DisplayMetrics {
        bounds,
        scale,
        refresh_hz,
        target_clock_hz,
    };

    if hmon_raw != 0 {
        if let Ok(mut guard) = METRICS_CACHE.lock() {
            *guard = Some(CachedMonitorMetrics {
                hmonitor: hmon_raw,
                checked_at: Instant::now(),
                metrics,
            });
        }
    }
    metrics
}

pub fn get_display_metrics_for_rect(rect: RectI) -> DisplayMetrics {
    get_display_metrics_for_point(PointI::new(
        rect.left + 1.max(rect.width() / 2),
        rect.top + 1.max(rect.height() / 2),
    ))
}

#[inline]
pub fn is_valid_window(hwnd: HWND) -> bool {
    // SAFETY: `IsWindow` safely validates any HWND value without dereferencing user pointers.
    !hwnd.0.is_null() && unsafe { IsWindow(hwnd) }.as_bool()
}

#[inline]
pub fn is_window_visible(hwnd: HWND) -> bool {
    // SAFETY: `IsWindowVisible` safely checks visibility for any HWND handle.
    !hwnd.0.is_null() && unsafe { IsWindowVisible(hwnd) }.as_bool()
}

#[inline]
pub fn is_window_minimized(hwnd: HWND) -> bool {
    // SAFETY: `IsIconic` safely checks minimized state for any HWND handle.
    !hwnd.0.is_null() && unsafe { IsIconic(hwnd) }.as_bool()
}

pub fn is_window_cloaked(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    let mut cloaked = 0i32;
    // SAFETY: `cloaked` is a valid 4-byte `i32` matching `DWMWA_CLOAKED`.
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut i32 as *mut c_void,
            size_of::<i32>() as u32,
        )
        .is_ok()
            && cloaked != 0
    }
}

pub fn window_rect(hwnd: HWND) -> Option<RectI> {
    if hwnd.0.is_null() {
        return None;
    }
    let mut rc = RECT::default();
    // SAFETY: `rc` is a valid stack `RECT`.
    if unsafe { GetWindowRect(hwnd, &mut rc) }.is_ok() {
        Some(RectI::from(rc))
    } else {
        None
    }
}

pub fn extended_frame_bounds(hwnd: HWND) -> Option<RectI> {
    if hwnd.0.is_null() {
        return None;
    }
    let mut rc = RECT::default();
    // SAFETY: `rc` is a valid stack `RECT` matching `DWMWA_EXTENDED_FRAME_BOUNDS`.
    if unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rc as *mut RECT as *mut c_void,
            size_of::<RECT>() as u32,
        )
    }
    .is_ok()
    {
        let r = RectI::from(rc);
        if !r.is_empty() {
            return Some(r);
        }
    }
    window_rect(hwnd)
}

pub fn window_title(hwnd: HWND) -> String {
    if hwnd.0.is_null() {
        return String::new();
    }
    let mut buf = [0u16; 512];
    // SAFETY: `buf` is a mutable UTF-16 slice of 512 code units passed with its exact length.
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if len <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())])
    }
}

pub fn window_class_name(hwnd: HWND) -> String {
    if hwnd.0.is_null() {
        return String::new();
    }
    let mut buf = [0u16; 128];
    // SAFETY: `buf` is a mutable UTF-16 slice of 128 code units passed with its exact length.
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())])
    }
}

pub fn window_pid(hwnd: HWND) -> u32 {
    if hwnd.0.is_null() {
        return 0;
    }
    let mut pid = 0u32;
    // SAFETY: `pid` is a valid stack `u32` pointer.
    unsafe {
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    pid
}

#[inline]
pub fn foreground_window() -> HWND {
    // SAFETY: `GetForegroundWindow` takes no arguments and returns current foreground HWND or null.
    unsafe { GetForegroundWindow() }
}

pub fn foreground_owns(mut window: HWND) -> bool {
    let fg = foreground_window();
    if fg.0.is_null() {
        return false;
    }
    for _ in 0..20 {
        if window.0.is_null() {
            break;
        }
        if window == fg {
            return true;
        }
        // SAFETY: `GetWindow(..., GW_OWNER)` safely returns owner HWND or error/null.
        window = unsafe { GetWindow(window, GW_OWNER) }.unwrap_or_default();
    }
    false
}

pub fn physical_cursor_pos() -> Option<PointI> {
    let mut pt = POINT::default();
    // SAFETY: `pt` is a valid stack `POINT`.
    if unsafe { GetPhysicalCursorPos(&mut pt) }.is_ok() || unsafe { GetCursorPos(&mut pt) }.is_ok()
    {
        Some(PointI::new(pt.x, pt.y))
    } else {
        None
    }
}

pub fn set_physical_cursor_pos(x: i32, y: i32) -> bool {
    // SAFETY: `SetPhysicalCursorPos` / `SetCursorPos` take plain screen coordinates.
    unsafe { SetPhysicalCursorPos(x, y).is_ok() || SetCursorPos(x, y).is_ok() }
}

pub fn root_window_from_point(pt: PointI) -> HWND {
    // SAFETY: `WindowFromPoint` and `GetAncestor(..., GA_ROOT)` are safe Win32 window queries.
    unsafe {
        let hit = WindowFromPoint(POINT { x: pt.x, y: pt.y });
        if hit.0.is_null() {
            HWND::default()
        } else {
            let root = GetAncestor(hit, GA_ROOT);
            if root.0.is_null() {
                hit
            } else {
                root
            }
        }
    }
}

pub fn is_window_cleanly_visible_on_screen(
    hwnd: HWND,
    is_owned_overlay: impl Fn(isize) -> bool,
) -> bool {
    if is_window_minimized(hwnd) || !is_window_visible(hwnd) || is_window_cloaked(hwnd) {
        return false;
    }
    let Some(r) = window_rect(hwnd) else {
        return false;
    };
    if r.width() < 40 || r.height() < 40 {
        return false;
    }
    let vis = r.intersect(&virtual_screen_bounds());
    if (vis.width() as f64) < (r.width() as f64) * 0.85
        || (vis.height() as f64) < (r.height() as f64) * 0.85
    {
        return false;
    }
    let samples = [
        PointI::new(vis.left + vis.width() / 2, vis.top + vis.height() / 2),
        PointI::new(vis.left + vis.width() / 4, vis.top + vis.height() / 4),
        PointI::new(vis.left + vis.width() * 3 / 4, vis.top + vis.height() / 4),
        PointI::new(vis.left + vis.width() / 4, vis.top + vis.height() * 3 / 4),
        PointI::new(
            vis.left + vis.width() * 3 / 4,
            vis.top + vis.height() * 3 / 4,
        ),
    ];
    for sample in samples {
        let hit = root_window_from_point(sample);
        if hit != hwnd && !is_owned_overlay(hwnd_to_isize(hit)) {
            return false;
        }
    }
    true
}

// --- Strict JSON parameter helpers matching C# `Arguments` ---

pub fn json_str<'a>(args: &'a Value, key: &str, limit: usize) -> AgyResult<Option<&'a str>> {
    let Some(val) = args.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(text) = val.as_str() else {
        return Err(AgyError::invalid_argument(format!(
            "{key} must be a string."
        )));
    };
    if text.chars().count() > limit && text.len() > limit {
        return Err(AgyError::invalid_argument(format!(
            "{key} exceeds its length limit."
        )));
    }
    Ok(Some(text))
}

pub fn json_i32(args: &Value, key: &str, fallback: i32, min: i32, max: i32) -> AgyResult<i32> {
    let Some(val) = args.get(key) else {
        return Ok(fallback);
    };
    if val.is_null() {
        return Ok(fallback);
    }
    let num = val
        .as_i64()
        .or_else(|| {
            val.as_f64()
                .filter(|f| f.is_finite() && f.fract() == 0.0)
                .map(|f| f as i64)
        })
        .ok_or_else(|| AgyError::invalid_argument(format!("{key} is out of range.")))?;
    if num < (min as i64) || num > (max as i64) {
        return Err(AgyError::invalid_argument(format!(
            "{key} is out of range."
        )));
    }
    Ok(num as i32)
}

pub fn json_f64(args: &Value, key: &str, fallback: f64, min: f64, max: f64) -> AgyResult<f64> {
    let Some(val) = args.get(key) else {
        return Ok(fallback);
    };
    if val.is_null() {
        return Ok(fallback);
    }
    let num = val
        .as_f64()
        .ok_or_else(|| AgyError::invalid_argument(format!("{key} must be a number.")))?;
    if !num.is_finite() || num < min || num > max {
        return Err(AgyError::invalid_argument(format!(
            "{key} is out of range."
        )));
    }
    Ok(num)
}

pub fn json_bool(args: &Value, key: &str, fallback: bool) -> AgyResult<bool> {
    let Some(val) = args.get(key) else {
        return Ok(fallback);
    };
    if val.is_null() {
        return Ok(fallback);
    }
    val.as_bool()
        .ok_or_else(|| AgyError::invalid_argument(format!("{key} must be boolean.")))
}

pub fn trim_ellipsis(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        value.to_string()
    } else {
        let mut s: String = value.chars().take(max_chars).collect();
        s.push('…');
        s
    }
}
