use agy_protocol::{AgyError, AgyResult};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::io::{Read, Write};
use std::mem::{size_of, MaybeUninit};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::ptr;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, BOOL, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER,
    FILETIME, GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, HWND, LPARAM, POINT, RECT, STILL_ACTIVE,
    WAIT_ABANDONED, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, EnumDisplayMonitors, GetMonitorInfoW, MonitorFromWindow, HDC, HMONITOR,
    MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows::Win32::Networking::WinSock::{AF_INET, AF_INET6};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenElevation,
    TokenIntegrityLevel, TokenIsAppContainer, TokenIsRestricted, TokenSessionId, TokenUIAccess,
    TokenUser, PSID, SECURITY_ATTRIBUTES, TOKEN_ELEVATION, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
    TOKEN_USER,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::JobObjects::{
    JobObjectBasicUIRestrictions, QueryInformationJobObject, JOBOBJECT_BASIC_UI_RESTRICTIONS,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop,
    DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, UOI_NAME,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, CreateMutexW, CreateProcessW, DeleteProcThreadAttributeList,
    GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId, GetExitCodeProcess,
    GetProcessTimes, InitializeProcThreadAttributeList, OpenProcess, OpenProcessToken,
    QueryFullProcessImageNameW, ReleaseMutex, TerminateProcess, UpdateProcThreadAttribute,
    WaitForSingleObject, CREATE_NEW_CONSOLE, CREATE_UNICODE_ENVIRONMENT,
    EXTENDED_STARTUPINFO_PRESENT, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_ACCESS_RIGHTS,
    PROCESS_INFORMATION, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW,
};
use windows::Win32::UI::HiDpi::{
    GetAwarenessFromDpiAwarenessContext, GetThreadDpiAwarenessContext,
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetDoubleClickTime, IsWindowEnabled, SendInput, INPUT, INPUT_0,
    INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, DefWindowProcW, EnumChildWindows, EnumWindows, FindWindowExW, FindWindowW,
    GetAncestor, GetClassNameW, GetClipCursor, GetCursorPos, GetForegroundWindow, GetGUIThreadInfo,
    GetPhysicalCursorPos, GetSystemMetrics, GetWindow, GetWindowLongW, GetWindowRect,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, IsZoomed,
    PeekMessageW, PostMessageW, SendMessageW, SetForegroundWindow, SetPhysicalCursorPos,
    SetWindowPos, ShowWindow, SwitchToThisWindow, WindowFromPoint, GA_ROOT, GUITHREADINFO,
    GWL_EXSTYLE, GW_OWNER, MSG, PM_NOREMOVE, SET_WINDOW_POS_FLAGS, SHOW_WINDOW_CMD,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WM_CLOSE,
    WM_SYSCOMMAND, WS_EX_TOPMOST,
};

const DOTNET_FILETIME_OFFSET_TICKS: i64 = 504_911_232_000_000_000;
pub const INPUT_TAG: usize = 0x4147_5943;

#[repr(C)]
struct RtlOsVersionInfoW {
    dw_os_version_info_size: u32,
    dw_major_version: u32,
    dw_minor_version: u32,
    dw_build_number: u32,
    dw_platform_id: u32,
    sz_csd_version: [u16; 128],
}

#[link(name = "ntdll")]
extern "system" {
    fn RtlGetVersion(lp_version_information: *mut RtlOsVersionInfoW) -> i32;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WinRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl WinRect {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub const fn from_xywh(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            left: x,
            top: y,
            right: x.saturating_add(width),
            bottom: y.saturating_add(height),
        }
    }

    pub const fn width(&self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    pub const fn height(&self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }

    pub const fn is_empty(&self) -> bool {
        self.width() <= 0 || self.height() <= 0
    }

    pub fn intersects(&self, other: &Self) -> bool {
        !self.is_empty()
            && !other.is_empty()
            && self.left < other.right
            && self.right > other.left
            && self.top < other.bottom
            && self.bottom > other.top
    }

    pub fn contains_rect(&self, inner: &Self) -> bool {
        !self.is_empty()
            && !inner.is_empty()
            && inner.left >= self.left
            && inner.top >= self.top
            && inner.right <= self.right
            && inner.bottom <= self.bottom
    }

    pub fn contains_pt(&self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    pub fn intersect(&self, other: &Self) -> Self {
        let l = self.left.max(other.left);
        let t = self.top.max(other.top);
        let r = self.right.min(other.right);
        let b = self.bottom.min(other.bottom);
        if r <= l || b <= t {
            Self::default()
        } else {
            Self::new(l, t, r, b)
        }
    }

    pub fn union(&self, other: &Self) -> Self {
        if self.is_empty() {
            return *other;
        }
        if other.is_empty() {
            return *self;
        }
        Self::new(
            self.left.min(other.left),
            self.top.min(other.top),
            self.right.max(other.right),
            self.bottom.max(other.bottom),
        )
    }

    pub fn to_json(&self) -> Value {
        json!({
            "x": self.left,
            "y": self.top,
            "width": self.width(),
            "height": self.height()
        })
    }
}

impl From<RECT> for WinRect {
    fn from(r: RECT) -> Self {
        Self::new(r.left, r.top, r.right, r.bottom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WinPoint {
    pub x: i32,
    pub y: i32,
}

impl WinPoint {
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct FloatRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl FloatRect {
    pub fn is_empty(&self) -> bool {
        self.width <= 0.0 || self.height <= 0.0
    }

    pub fn right(&self) -> f64 {
        self.x + self.width
    }

    pub fn bottom(&self) -> f64 {
        self.y + self.height
    }

    pub fn to_win_rect_enclosing(&self) -> WinRect {
        if self.is_empty() {
            return WinRect::default();
        }
        WinRect::new(
            self.x.floor() as i32,
            self.y.floor() as i32,
            self.right().ceil() as i32,
            self.bottom().ceil() as i32,
        )
    }

    pub fn to_win_rect_trunc(&self) -> WinRect {
        if self.is_empty() {
            return WinRect::default();
        }
        WinRect::new(
            self.x as i32,
            self.y as i32,
            self.right() as i32,
            self.bottom() as i32,
        )
    }
}

#[derive(Debug, Clone)]
pub struct DisplayInfo {
    pub id: String,
    pub primary: bool,
    pub bounds: WinRect,
    pub work_area: WinRect,
}

pub fn set_dpi_awareness_per_monitor_v2() {
    // SAFETY: Process-wide Win32 DPI call; safe to ignore failure if already set by host.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

pub fn os_build_version() -> (u32, u32, u32) {
    let mut info = RtlOsVersionInfoW {
        dw_os_version_info_size: size_of::<RtlOsVersionInfoW>() as u32,
        dw_major_version: 10,
        dw_minor_version: 0,
        dw_build_number: 19041,
        dw_platform_id: 2,
        sz_csd_version: [0u16; 128],
    };
    // SAFETY: `info` is properly sized and initialized before calling `RtlGetVersion`.
    let status = unsafe { RtlGetVersion(&mut info) };
    if status == 0 {
        (
            info.dw_major_version,
            info.dw_minor_version,
            info.dw_build_number,
        )
    } else {
        (10, 0, 19041)
    }
}

pub fn os_version_string() -> String {
    let (maj, min, build) = os_build_version();
    format!("{maj}.{min}.{build}.0")
}

fn desktop_object_name(handle: isize) -> Option<String> {
    if handle == 0 {
        return None;
    }
    let mut buf = [0u16; 256];
    let mut needed = 0u32;
    // SAFETY: `handle` is an open Win32 desktop handle and `buf` has `512` bytes of writable storage.
    let ok = unsafe {
        GetUserObjectInformationW(
            HANDLE(handle as *mut c_void),
            UOI_NAME,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            (buf.len() * 2) as u32,
            Some(&mut needed),
        )
    }
    .is_ok();
    if !ok {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

pub fn interactive_desktop() -> bool {
    // SAFETY: Queries the active input desktop with read-only access and closes the handle immediately.
    let Ok(input) =
        (unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) })
    else {
        return false;
    };
    if input.is_invalid() || input.0.is_null() {
        return false;
    }
    // SAFETY: `GetCurrentThreadId` and `GetThreadDesktop` have no memory hazards; thread desktop is not closed.
    let cur_desk = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
    let current_name = cur_desk
        .ok()
        .and_then(|d| desktop_object_name(d.0 as isize));
    let receiving_name = desktop_object_name(input.0 as isize);
    // SAFETY: Closes the handle returned by `OpenInputDesktop`.
    unsafe {
        let _ = CloseDesktop(input);
    }
    match (current_name, receiving_name) {
        (Some(cur), Some(rec)) => {
            cur.eq_ignore_ascii_case("Default") && cur.eq_ignore_ascii_case(&rec)
        }
        _ => false,
    }
}

pub fn virtual_screen_rect() -> WinRect {
    // SAFETY: `GetSystemMetrics` is a pure Win32 metric read.
    unsafe {
        let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let width = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let height = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        WinRect::from_xywh(left, top, width, height)
    }
}

pub fn list_displays() -> Vec<DisplayInfo> {
    unsafe extern "system" fn monitor_enum_proc(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        // SAFETY: `lparam` is `&mut Vec<DisplayInfo>` created in `list_displays` on this stack frame.
        let out = unsafe { &mut *(lparam.0 as *mut Vec<DisplayInfo>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: `info` has `cbSize` set to `size_of::<MONITORINFOEXW>()`.
        if unsafe {
            GetMonitorInfoW(
                hmon,
                (&mut info as *mut MONITORINFOEXW).cast::<MONITORINFO>(),
            )
        }
        .as_bool()
        {
            let name_len = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let id = String::from_utf16_lossy(&info.szDevice[..name_len]);
            let primary = (info.monitorInfo.dwFlags & 1) != 0;
            out.push(DisplayInfo {
                id,
                primary,
                bounds: WinRect::from(info.monitorInfo.rcMonitor),
                work_area: WinRect::from(info.monitorInfo.rcWork),
            });
        }
        BOOL(1)
    }

    let mut displays = Vec::new();
    // SAFETY: `monitor_enum_proc` mutates `displays` synchronously during `EnumDisplayMonitors`.
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(monitor_enum_proc),
            LPARAM((&mut displays as *mut Vec<DisplayInfo>) as isize),
        );
    }
    displays
}

pub fn display_for_hwnd(hwnd: isize) -> Option<DisplayInfo> {
    // SAFETY: `MonitorFromWindow` accepts any HWND and falls back to nearest monitor.
    let hmon = unsafe { MonitorFromWindow(HWND(hwnd as *mut c_void), MONITOR_DEFAULTTONEAREST) };
    if hmon.is_invalid() {
        return list_displays().into_iter().next();
    }
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: `info` has `cbSize` initialized properly.
    if unsafe {
        GetMonitorInfoW(
            hmon,
            (&mut info as *mut MONITORINFOEXW).cast::<MONITORINFO>(),
        )
    }
    .as_bool()
    {
        let name_len = info
            .szDevice
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(info.szDevice.len());
        Some(DisplayInfo {
            id: String::from_utf16_lossy(&info.szDevice[..name_len]),
            primary: (info.monitorInfo.dwFlags & 1) != 0,
            bounds: WinRect::from(info.monitorInfo.rcMonitor),
            work_area: WinRect::from(info.monitorInfo.rcWork),
        })
    } else {
        list_displays().into_iter().next()
    }
}

pub fn hwnd_from_isize(raw: isize) -> HWND {
    HWND(raw as *mut c_void)
}

pub fn is_window(hwnd: isize) -> bool {
    // SAFETY: `IsWindow` safely validates any integer handle value.
    hwnd != 0 && unsafe { IsWindow(hwnd_from_isize(hwnd)).as_bool() }
}

pub fn is_window_visible(hwnd: isize) -> bool {
    // SAFETY: `IsWindowVisible` safely checks window style visibility.
    hwnd != 0 && unsafe { IsWindowVisible(hwnd_from_isize(hwnd)).as_bool() }
}

pub fn is_window_enabled(hwnd: isize) -> bool {
    // SAFETY: `IsWindowEnabled` safely checks window enabled state.
    hwnd != 0 && unsafe { IsWindowEnabled(hwnd_from_isize(hwnd)).as_bool() }
}

pub fn is_iconic(hwnd: isize) -> bool {
    // SAFETY: `IsIconic` safely checks minimized state.
    hwnd != 0 && unsafe { IsIconic(hwnd_from_isize(hwnd)).as_bool() }
}

pub fn is_zoomed(hwnd: isize) -> bool {
    // SAFETY: `IsZoomed` safely checks maximized state.
    hwnd != 0 && unsafe { IsZoomed(hwnd_from_isize(hwnd)).as_bool() }
}

pub fn is_topmost(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    // SAFETY: `GetWindowLongW` safely reads extended window styles.
    let ex = unsafe { GetWindowLongW(hwnd_from_isize(hwnd), GWL_EXSTYLE) } as u32;
    (ex & WS_EX_TOPMOST.0) != 0
}

pub fn is_cloaked(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    let mut cloaked: i32 = 0;
    // SAFETY: `cloaked` is a valid 4-byte `i32` output buffer for `DWMWA_CLOAKED`.
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd_from_isize(hwnd),
            DWMWA_CLOAKED,
            (&mut cloaked as *mut i32).cast::<c_void>(),
            size_of::<i32>() as u32,
        )
    };
    hr.is_ok() && cloaked != 0
}

pub fn window_rect(hwnd: isize) -> Option<WinRect> {
    if hwnd == 0 {
        return None;
    }
    let mut rect = RECT::default();
    // SAFETY: `rect` is a valid stack `RECT` pointer.
    if unsafe { GetWindowRect(hwnd_from_isize(hwnd), &mut rect) }.is_ok() {
        Some(WinRect::from(rect))
    } else {
        None
    }
}

pub fn extended_frame_bounds(hwnd: isize) -> Option<WinRect> {
    if hwnd == 0 {
        return None;
    }
    let mut rect = RECT::default();
    // SAFETY: `rect` is a valid 16-byte `RECT` buffer for `DWMWA_EXTENDED_FRAME_BOUNDS`.
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd_from_isize(hwnd),
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut rect as *mut RECT).cast::<c_void>(),
            size_of::<RECT>() as u32,
        )
    };
    if hr.is_ok() {
        Some(WinRect::from(rect))
    } else {
        window_rect(hwnd)
    }
}

pub fn window_text(hwnd: isize) -> String {
    if hwnd == 0 {
        return String::new();
    }
    let mut buf = [0u16; 1024];
    // SAFETY: `buf` is a writable UTF-16 slice passed to `GetWindowTextW`.
    let len = unsafe { GetWindowTextW(hwnd_from_isize(hwnd), &mut buf) };
    if len <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())])
    }
}

pub fn window_class_name(hwnd: isize) -> String {
    if hwnd == 0 {
        return String::new();
    }
    let mut buf = [0u16; 256];
    // SAFETY: `buf` is a writable UTF-16 slice passed to `GetClassNameW`.
    let len = unsafe { GetClassNameW(hwnd_from_isize(hwnd), &mut buf) };
    if len <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())])
    }
}

pub fn window_thread_pid(hwnd: isize) -> (u32, u32) {
    if hwnd == 0 {
        return (0, 0);
    }
    let mut pid = 0u32;
    // SAFETY: `pid` is a valid output pointer for `GetWindowThreadProcessId`.
    let tid = unsafe { GetWindowThreadProcessId(hwnd_from_isize(hwnd), Some(&mut pid)) };
    (tid, pid)
}

pub fn foreground_window() -> isize {
    // SAFETY: Pure Win32 foreground query.
    unsafe { GetForegroundWindow().0 as isize }
}

pub fn get_owned_window(hwnd: isize) -> isize {
    if hwnd == 0 {
        return 0;
    }
    // SAFETY: `GetWindow(GW_OWNER)` safely returns the owner HWND or null.
    unsafe {
        GetWindow(hwnd_from_isize(hwnd), GW_OWNER)
            .map(|h| h.0 as isize)
            .unwrap_or(0)
    }
}

pub fn is_owned_by_window(candidate: isize, owner: isize) -> bool {
    if candidate == 0 || owner == 0 || candidate == owner {
        return false;
    }
    let mut cur = get_owned_window(candidate);
    for _ in 0..12 {
        if cur == 0 {
            break;
        }
        if cur == owner {
            return true;
        }
        cur = get_owned_window(cur);
    }
    false
}

pub fn foreground_owns(mut window: isize) -> bool {
    let fg = foreground_window();
    if fg == 0 {
        return false;
    }
    for _ in 0..20 {
        if window == 0 {
            break;
        }
        if window == fg {
            return true;
        }
        window = get_owned_window(window);
    }
    false
}

pub fn root_ancestor(hwnd: isize) -> isize {
    if hwnd == 0 {
        return 0;
    }
    // SAFETY: `GetAncestor(GA_ROOT)` safely traverses parent chain to top-level window.
    unsafe { GetAncestor(hwnd_from_isize(hwnd), GA_ROOT).0 as isize }
}

pub fn window_from_point(pt: WinPoint) -> isize {
    // SAFETY: `WindowFromPoint` safely hit-tests screen coordinates.
    unsafe { WindowFromPoint(POINT { x: pt.x, y: pt.y }).0 as isize }
}

pub fn find_window_by_class(class_name: &str) -> isize {
    let wide: Vec<u16> = class_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` is null-terminated and valid for the duration of `FindWindowW`.
    unsafe {
        FindWindowW(PCWSTR(wide.as_ptr()), PCWSTR::null())
            .map(|h| h.0 as isize)
            .unwrap_or(0)
    }
}

pub fn enumerate_win32_top_windows() -> Vec<isize> {
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to `(Vec<isize>, HashSet<isize>)` on the caller's stack.
        let (list, seen) = unsafe { &mut *(lparam.0 as *mut (Vec<isize>, HashSet<isize>)) };
        let raw = hwnd.0 as isize;
        if raw != 0 && seen.insert(raw) {
            list.push(raw);
        }
        BOOL(1)
    }

    let mut state: (Vec<isize>, HashSet<isize>) =
        (Vec::with_capacity(128), HashSet::with_capacity(128));
    // SAFETY: `enum_proc` runs synchronously before `EnumWindows` returns.
    unsafe {
        let _ = EnumWindows(
            Some(enum_proc),
            LPARAM((&mut state as *mut (Vec<isize>, HashSet<isize>)) as isize),
        );
    }

    let mut after = HWND::default();
    for _ in 0..1500 {
        // SAFETY: Sibling walk of top-level desktop windows via `FindWindowExW`.
        let Ok(next) = (unsafe { FindWindowExW(None, after, PCWSTR::null(), PCWSTR::null()) })
        else {
            break;
        };
        if next.0.is_null() || next == after {
            break;
        }
        let raw = next.0 as isize;
        if state.1.insert(raw) {
            state.0.push(raw);
        }
        after = next;
    }

    let taskbar = find_window_by_class("Shell_TrayWnd");
    if taskbar != 0 && state.1.insert(taskbar) {
        state.0.push(taskbar);
    }
    state.0
}

pub fn enumerate_child_windows(parent_hwnd: isize) -> Vec<isize> {
    unsafe extern "system" fn child_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to `Vec<isize>` on the caller's stack.
        let list = unsafe { &mut *(lparam.0 as *mut Vec<isize>) };
        let raw = hwnd.0 as isize;
        if raw != 0 && list.len() < 1024 {
            list.push(raw);
        }
        BOOL(1)
    }

    let mut list = Vec::new();
    if parent_hwnd == 0 {
        return list;
    }
    // SAFETY: `child_proc` runs synchronously during `EnumChildWindows`.
    unsafe {
        let _ = EnumChildWindows(
            hwnd_from_isize(parent_hwnd),
            Some(child_proc),
            LPARAM((&mut list as *mut Vec<isize>) as isize),
        );
    }
    list
}

pub fn show_window(hwnd: isize, cmd: i32) -> bool {
    if hwnd == 0 {
        return false;
    }
    // SAFETY: Standard Win32 `ShowWindow` call.
    unsafe { ShowWindow(hwnd_from_isize(hwnd), SHOW_WINDOW_CMD(cmd)).as_bool() }
}

pub fn set_window_pos(
    hwnd: isize,
    insert_after: isize,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    flags: u32,
) -> bool {
    if hwnd == 0 {
        return false;
    }
    // SAFETY: Standard Win32 `SetWindowPos` call with validated integer coordinates and flags.
    unsafe {
        SetWindowPos(
            hwnd_from_isize(hwnd),
            hwnd_from_isize(insert_after),
            x,
            y,
            width,
            height,
            SET_WINDOW_POS_FLAGS(flags),
        )
        .is_ok()
    }
}

pub fn post_close_message(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    // SAFETY: Asynchronous `WM_CLOSE` post to target top-level window.
    unsafe { PostMessageW(hwnd_from_isize(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)).is_ok() }
}

pub fn send_em_setsel(hwnd: isize, start: usize, end: usize) {
    if hwnd == 0 {
        return;
    }
    // SAFETY: Standard Win32 `EM_SETSEL` (0x00B1) message for edit controls.
    unsafe {
        let _ = SendMessageW(
            hwnd_from_isize(hwnd),
            0x00B1,
            WPARAM(start),
            LPARAM(end as isize),
        );
    }
}

pub fn activate_start_menu_via_cmd_hwnd(cmd_hwnd: HWND) -> bool {
    if cmd_hwnd.0.is_null() {
        return false;
    }
    // SAFETY: Sends `WM_SYSCOMMAND` (`0x0112`) with `SC_TASKLIST` (`0xF130`) through `DefWindowProcW` on our STA command HWND.
    unsafe {
        let _ = DefWindowProcW(cmd_hwnd, WM_SYSCOMMAND, WPARAM(0xF130), LPARAM(0));
    }
    true
}

pub fn activate_window<F, D>(hwnd: isize, mut uia_focus: F, mut delay_ms: D) -> bool
where
    F: FnMut(isize),
    D: FnMut(u64),
{
    if hwnd == 0 || !is_window(hwnd) {
        return false;
    }
    if is_iconic(hwnd) {
        show_window(hwnd, 9);
    }
    if foreground_window() == hwnd {
        return true;
    }
    let w = hwnd_from_isize(hwnd);
    // SAFETY: Standard Win32 foreground request.
    unsafe {
        let _ = SetForegroundWindow(w);
    }
    if foreground_window() == hwnd {
        return true;
    }

    uia_focus(hwnd);
    if foreground_window() == hwnd {
        return true;
    }

    // SAFETY: `SwitchToThisWindow` requests shell foreground activation.
    unsafe {
        SwitchToThisWindow(w, false);
    }
    for _ in 0..6 {
        if foreground_window() == hwnd {
            return true;
        }
        delay_ms(25);
    }

    let mut msg = MSG::default();
    // SAFETY: Ensures thread message queue exists before temporary `AttachThreadInput`.
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
    }
    // SAFETY: Thread IDs are read without side effects; `AttachThreadInput` attachments are detached before returning.
    let current_tid = unsafe { GetCurrentThreadId() };
    let (fg_tid, _) = window_thread_pid(foreground_window());
    let (target_tid, _) = window_thread_pid(hwnd);

    // SAFETY: Temporarily joins foreground/target input queues; always detached in RAII guard below.
    let attached_fg = fg_tid != 0
        && fg_tid != current_tid
        && unsafe { AttachThreadInput(current_tid, fg_tid, true).as_bool() };
    let attached_target = target_tid != 0
        && target_tid != current_tid
        && target_tid != fg_tid
        && unsafe { AttachThreadInput(current_tid, target_tid, true).as_bool() };

    struct DetachGuard {
        current_tid: u32,
        fg_tid: u32,
        target_tid: u32,
        attached_fg: bool,
        attached_target: bool,
    }
    impl Drop for DetachGuard {
        fn drop(&mut self) {
            // SAFETY: Reverses exact `AttachThreadInput` attachments established above.
            unsafe {
                if self.attached_target {
                    let _ = AttachThreadInput(self.current_tid, self.target_tid, false);
                }
                if self.attached_fg {
                    let _ = AttachThreadInput(self.current_tid, self.fg_tid, false);
                }
            }
        }
    }
    let _guard = DetachGuard {
        current_tid,
        fg_tid,
        target_tid,
        attached_fg,
        attached_target,
    };

    // SAFETY: Brings `w` to top and requests foreground focus.
    unsafe {
        let _ = BringWindowToTop(w);
        let _ = SetForegroundWindow(w);
    }
    for _ in 0..10 {
        if foreground_window() == hwnd {
            return true;
        }
        delay_ms(30);
    }
    false
}

pub fn caret_rectangle(window_hwnd: isize) -> Option<FloatRect> {
    if window_hwnd == 0 {
        return None;
    }
    let (tid, _) = window_thread_pid(window_hwnd);
    if tid == 0 {
        return None;
    }
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info.cbSize` is initialized to `size_of::<GUITHREADINFO>()`.
    if unsafe { GetGUIThreadInfo(tid, &mut info) }.is_err() {
        return None;
    }
    let caret_hwnd = info.hwndCaret.0 as isize;
    let caret_h = info.rcCaret.bottom - info.rcCaret.top;
    let caret_w = info.rcCaret.right - info.rcCaret.left;
    if caret_hwnd == 0 || root_ancestor(caret_hwnd) != window_hwnd || caret_h <= 0 {
        return None;
    }
    let mut pt = POINT {
        x: info.rcCaret.left,
        y: info.rcCaret.top,
    };
    // SAFETY: Converts caret client coordinates to screen coordinates.
    if !unsafe { ClientToScreen(info.hwndCaret, &mut pt).as_bool() } {
        return None;
    }
    Some(FloatRect {
        x: pt.x as f64,
        y: pt.y as f64,
        width: (caret_w.max(2)) as f64,
        height: caret_h as f64,
    })
}

pub fn current_pid() -> u32 {
    // SAFETY: Pure Win32 current process ID read.
    unsafe { GetCurrentProcessId() }
}

pub fn current_session_id() -> u32 {
    process_session_id(current_pid()).unwrap_or(0)
}

pub fn process_session_id(pid: u32) -> Option<u32> {
    token_u32_flag(pid, TokenSessionId).map(|v| v as u32)
}

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0 .0.is_null() {
            // SAFETY: Owned Win32 kernel handle closed once on drop.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

fn filetime_to_dotnet_ticks(ft: FILETIME) -> i64 {
    let raw = ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
    (raw as i64).saturating_add(DOTNET_FILETIME_OFFSET_TICKS)
}

pub fn process_started_ticks(pid: u32) -> AgyResult<i64> {
    if pid == 0 {
        return Ok(0);
    }
    // SAFETY: Opens target process with minimal `PROCESS_QUERY_LIMITED_INFORMATION` rights.
    let proc = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(h) if !h.is_invalid() && !h.0.is_null() => HandleGuard(h),
        _ => {
            // SAFETY: Reads thread-local Win32 error immediately after `OpenProcess` failure.
            let err = unsafe { GetLastError() };
            if err == ERROR_INVALID_PARAMETER {
                return Err(AgyError::new(
                    "STALE_REF",
                    "The owning process exited. Observe again.",
                ));
            }
            return Err(AgyError::new(
                "PERMISSION_DENIED",
                "The process generation could not be read, so its control identity cannot be proven.",
            ));
        }
    };
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: All four `FILETIME` pointers are valid stack locals.
    if unsafe { GetProcessTimes(proc.0, &mut created, &mut exited, &mut kernel, &mut user) }
        .is_err()
    {
        return Err(AgyError::new(
            "PERMISSION_DENIED",
            "The process generation could not be read, so its control identity cannot be proven.",
        ));
    }
    Ok(filetime_to_dotnet_ticks(created))
}

pub fn executable_path(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    // SAFETY: Minimal query handle opened and closed via `HandleGuard`.
    let proc =
        HandleGuard(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?);
    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` has `len` writable UTF-16 elements.
    if unsafe {
        QueryFullProcessImageNameW(
            proc.0,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .is_ok()
        && len > 0
    {
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    } else {
        None
    }
}

pub fn process_name(pid: u32) -> String {
    if let Some(exe) = executable_path(pid) {
        if let Some(stem) = Path::new(&exe).file_stem().and_then(|s| s.to_str()) {
            return stem.to_string();
        }
    }
    // Toolhelp fallback for system processes whose full path isn't readable
    if let Some(name) = toolhelp_process_name(pid) {
        return Path::new(&name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&name)
            .to_string();
    }
    "unavailable".to_string()
}

fn toolhelp_process_name(target_pid: u32) -> Option<String> {
    // SAFETY: Creates a read-only process list snapshot.
    let snap = HandleGuard(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.ok()?);
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: `entry.dwSize` is initialized before `Process32FirstW` / `Process32NextW`.
    if unsafe { Process32FirstW(snap.0, &mut entry) }.is_ok() {
        loop {
            if entry.th32ProcessID == target_pid {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                return Some(String::from_utf16_lossy(&entry.szExeFile[..len]));
            }
            // SAFETY: Continues iterating valid snapshot.
            if unsafe { Process32NextW(snap.0, &mut entry) }.is_err() {
                break;
            }
        }
    }
    None
}

pub fn processes_by_name(name_or_stem: &str) -> Vec<u32> {
    let target_stem = Path::new(name_or_stem)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(name_or_stem);
    let mut out = Vec::new();
    // SAFETY: Read-only Toolhelp process snapshot.
    let Ok(raw_snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return out;
    };
    let snap = HandleGuard(raw_snap);
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: `entry.dwSize` is set accurately.
    if unsafe { Process32FirstW(snap.0, &mut entry) }.is_ok() {
        loop {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let exe = String::from_utf16_lossy(&entry.szExeFile[..len]);
            let stem = Path::new(&exe)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&exe);
            if stem.eq_ignore_ascii_case(target_stem) {
                out.push(entry.th32ProcessID);
            }
            // SAFETY: Valid snapshot iteration.
            if unsafe { Process32NextW(snap.0, &mut entry) }.is_err() {
                break;
            }
        }
    }
    out
}

pub fn is_descendant_process(mut candidate: u32, root: u32) -> bool {
    if candidate == root {
        return true;
    }
    // SAFETY: Read-only Toolhelp process snapshot.
    let Ok(raw_snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return false;
    };
    let snap = HandleGuard(raw_snap);
    let mut parents = HashMap::new();
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: `entry.dwSize` is set accurately.
    if unsafe { Process32FirstW(snap.0, &mut entry) }.is_ok() {
        while parents.len() < 10_000 {
            parents.insert(entry.th32ProcessID, entry.th32ParentProcessID);
            // SAFETY: Valid snapshot iteration.
            if unsafe { Process32NextW(snap.0, &mut entry) }.is_err() {
                break;
            }
        }
    }
    for _ in 0..40 {
        if candidate == 0 {
            break;
        }
        if candidate == root {
            return true;
        }
        let Some(&parent) = parents.get(&candidate) else {
            return false;
        };
        if parent == candidate {
            return false;
        }
        candidate = parent;
    }
    false
}

pub fn terminate_process_generation(
    pid: u32,
    expected_started: i64,
    wait_ms: u32,
) -> AgyResult<bool> {
    const PROCESS_SYNCHRONIZE: PROCESS_ACCESS_RIGHTS = PROCESS_ACCESS_RIGHTS(0x0010_0000);
    // SAFETY: Opens explicit selected process handle to verify generation before terminating.
    let proc = HandleGuard(
        unsafe {
            OpenProcess(
                PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                pid,
            )
        }
        .map_err(|_| {
            AgyError::new(
                "PERMISSION_DENIED",
                "Could not open target process for termination.",
            )
        })?,
    );
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: Valid stack `FILETIME` pointers.
    if unsafe { GetProcessTimes(proc.0, &mut created, &mut exited, &mut kernel, &mut user) }
        .is_err()
        || filetime_to_dotnet_ticks(created) != expected_started
    {
        return Err(AgyError::new(
            "WINDOW_CHANGED",
            "Process generation changed before force close. No termination was sent.",
        ));
    }
    // SAFETY: Generation matches `expected_started`; terminates only this single process handle.
    let _ = unsafe { TerminateProcess(proc.0, 1) };
    // SAFETY: Waits on valid `SYNCHRONIZE` handle.
    let waited = unsafe { WaitForSingleObject(proc.0, wait_ms) };
    Ok(waited == WAIT_OBJECT_0)
}

fn sid_to_string(sid: PSID) -> Option<String> {
    if sid.is_invalid() || sid.0.is_null() {
        return None;
    }
    let mut str_ptr = PWSTR::null();
    // SAFETY: `ConvertSidToStringSidW` allocates a null-terminated buffer freed with `LocalFree`.
    if unsafe { ConvertSidToStringSidW(sid, &mut str_ptr) }.is_err() || str_ptr.is_null() {
        return None;
    }
    // SAFETY: `str_ptr` is null-terminated UTF-16 allocated by Windows.
    let text = unsafe { str_ptr.to_string() }.ok();
    // SAFETY: Frees buffer allocated by `ConvertSidToStringSidW`.
    unsafe {
        let _ = LocalFree(HLOCAL(str_ptr.0.cast::<c_void>()));
    }
    text
}

pub fn process_user_sid(pid: u32) -> Option<String> {
    // SAFETY: Opens target process and token with query-only rights.
    let proc =
        HandleGuard(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?);
    let mut tok = HANDLE::default();
    // SAFETY: Opens read-only `TOKEN_QUERY` handle.
    unsafe { OpenProcessToken(proc.0, TOKEN_QUERY, &mut tok).ok()? };
    let tok = HandleGuard(tok);
    let mut needed = 0u32;
    // SAFETY: Queries required buffer size for `TokenUser`.
    let _ = unsafe { GetTokenInformation(tok.0, TokenUser, None, 0, &mut needed) };
    if needed == 0 || needed > 65536 {
        return None;
    }
    let mut buf = vec![0u8; needed as usize];
    // SAFETY: `buf` is sized to `needed` bytes.
    unsafe {
        GetTokenInformation(
            tok.0,
            TokenUser,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            needed,
            &mut needed,
        )
        .ok()?;
    }
    // SAFETY: `buf` holds a `TOKEN_USER` struct whose `User.Sid` points inside `buf`.
    let tu = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
    sid_to_string(tu.User.Sid)
}

pub fn current_user_sid() -> Option<String> {
    process_user_sid(current_pid())
}

pub fn is_elevated() -> bool {
    let mut tok = HANDLE::default();
    // SAFETY: Opens current process token with read-only `TOKEN_QUERY`.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) }.is_err() {
        return false;
    }
    let tok = HandleGuard(tok);
    let mut elev = TOKEN_ELEVATION::default();
    let mut needed = 0u32;
    // SAFETY: `elev` is a valid `TOKEN_ELEVATION` struct.
    if unsafe {
        GetTokenInformation(
            tok.0,
            TokenElevation,
            Some((&mut elev as *mut TOKEN_ELEVATION).cast::<c_void>()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut needed,
        )
    }
    .is_ok()
    {
        elev.TokenIsElevated != 0
    } else {
        false
    }
}

pub fn integrity_level(pid: u32) -> (Option<i32>, u32) {
    if pid == 0 {
        return (None, 0);
    }
    // SAFETY: Query-only process handle.
    let proc = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(h) if !h.is_invalid() && !h.0.is_null() => HandleGuard(h),
        _ => {
            // SAFETY: Immediate Win32 last-error read.
            return (None, unsafe { GetLastError().0 });
        }
    };
    let mut tok = HANDLE::default();
    // SAFETY: Query-only token handle.
    if unsafe { OpenProcessToken(proc.0, TOKEN_QUERY, &mut tok) }.is_err() {
        return (None, unsafe { GetLastError().0 });
    }
    let tok = HandleGuard(tok);
    let mut needed = 0u32;
    // SAFETY: Queries size for `TokenIntegrityLevel`.
    let _ = unsafe { GetTokenInformation(tok.0, TokenIntegrityLevel, None, 0, &mut needed) };
    if needed == 0 || needed > 65536 {
        return (None, 0);
    }
    let mut buf = vec![0u8; needed as usize];
    // SAFETY: `buf` has `needed` writable bytes.
    if unsafe {
        GetTokenInformation(
            tok.0,
            TokenIntegrityLevel,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            needed,
            &mut needed,
        )
    }
    .is_err()
    {
        return (None, unsafe { GetLastError().0 });
    }
    // SAFETY: `buf` contains a valid `TOKEN_MANDATORY_LABEL` with an internal `PSID`.
    unsafe {
        let label = &*(buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>());
        let sid = label.Label.Sid;
        if sid.is_invalid() || sid.0.is_null() {
            return (None, 0);
        }
        let count_ptr = GetSidSubAuthorityCount(sid);
        if count_ptr.is_null() || *count_ptr == 0 {
            return (None, 0);
        }
        let sub_ptr = GetSidSubAuthority(sid, (*count_ptr as u32) - 1);
        if sub_ptr.is_null() {
            return (None, 0);
        }
        (Some(*sub_ptr as i32), 0)
    }
}

pub fn require_input_privilege(target_pid: u32) -> AgyResult<()> {
    let (current, _) = integrity_level(current_pid());
    let (target, err) = integrity_level(target_pid);
    if let Some(cur) = current {
        if target.is_none() && err == ERROR_ACCESS_DENIED.0 {
            return Err(AgyError::with_details(
                "PERMISSION_DENIED",
                "The target process is elevated or protected (access denied). Input was not sent.",
                json!({ "helper_integrity": cur }),
            ));
        }
        if let Some(tgt) = target {
            if tgt > cur {
                return Err(AgyError::with_details(
                    "PERMISSION_DENIED",
                    "The target has a higher Windows integrity level. Input was not sent.",
                    json!({ "helper_integrity": cur, "target_integrity": tgt }),
                ));
            }
        }
    }
    Ok(())
}

fn token_u32_flag(
    pid: u32,
    class: windows::Win32::Security::TOKEN_INFORMATION_CLASS,
) -> Option<i32> {
    // SAFETY: Query-only process and token handles.
    let proc =
        HandleGuard(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?);
    let mut tok = HANDLE::default();
    unsafe { OpenProcessToken(proc.0, TOKEN_QUERY, &mut tok).ok()? };
    let tok = HandleGuard(tok);
    let mut val = 0i32;
    let mut needed = 0u32;
    // SAFETY: `val` is a 4-byte integer buffer matching 32-bit token flags.
    if unsafe {
        GetTokenInformation(
            tok.0,
            class,
            Some((&mut val as *mut i32).cast::<c_void>()),
            4,
            &mut needed,
        )
    }
    .is_ok()
    {
        Some(val)
    } else {
        None
    }
}

pub fn token_flags(pid: u32) -> Value {
    json!({
        "restricted": token_u32_flag(pid, TokenIsRestricted),
        "ui_access": token_u32_flag(pid, TokenUIAccess),
        "app_container": token_u32_flag(pid, TokenIsAppContainer),
        "session_id": token_u32_flag(pid, TokenSessionId),
    })
}

pub fn job_ui_limits() -> Option<u32> {
    let mut restrictions = JOBOBJECT_BASIC_UI_RESTRICTIONS::default();
    let mut written = 0u32;
    // SAFETY: Passing `None` queries the current process's job object UI restrictions.
    if unsafe {
        QueryInformationJobObject(
            None,
            JobObjectBasicUIRestrictions,
            (&mut restrictions as *mut JOBOBJECT_BASIC_UI_RESTRICTIONS).cast::<c_void>(),
            size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>() as u32,
            Some(&mut written),
        )
    }
    .is_ok()
    {
        Some(restrictions.UIRestrictionsClass.0)
    } else {
        None
    }
}

pub fn dpi_awareness_diagnostic() -> i32 {
    // SAFETY: Pure thread DPI context read.
    unsafe { GetAwarenessFromDpiAwarenessContext(GetThreadDpiAwarenessContext()).0 }
}

pub fn cursor_and_clip_diagnostic() -> (WinPoint, WinPoint, WinRect) {
    let mut logical = POINT::default();
    let mut physical = POINT::default();
    let mut clip = RECT::default();
    // SAFETY: Stack-allocated output structs for cursor and clip rect queries.
    unsafe {
        let _ = GetCursorPos(&mut logical);
        let _ = GetPhysicalCursorPos(&mut physical);
        let _ = GetClipCursor(&mut clip);
    }
    (
        WinPoint::new(logical.x, logical.y),
        WinPoint::new(physical.x, physical.y),
        WinRect::from(clip),
    )
}

pub fn control_scope_suffix() -> String {
    let Ok(raw) = std::env::var("AGY_DESKTOP_TEST_SCOPE") else {
        return String::new();
    };
    if raw.len() == 32 && raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        format!(".test.{}", raw.to_ascii_lowercase())
    } else {
        String::new()
    }
}

pub struct InputLease {
    mutex: HANDLE,
    acquired: bool,
}

impl InputLease {
    pub fn acquire() -> AgyResult<Self> {
        let user = current_user_sid()
            .or_else(|| std::env::var("USERNAME").ok())
            .unwrap_or_else(|| "default".to_string());
        let name = format!(
            "Local\\AgyComputerUse.Input.{user}{}",
            control_scope_suffix()
        );
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: Creates or opens named per-user input serialization mutex.
        let mutex = unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) }.map_err(|_| {
            AgyError::new(
                "INPUT_BUSY",
                "Could not open desktop input serialization mutex.",
            )
        })?;
        // SAFETY: Waits up to 1500ms; `WAIT_ABANDONED` also transfers ownership to this thread.
        let wait = unsafe { WaitForSingleObject(mutex, 1500) };
        if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
            Ok(Self {
                mutex,
                acquired: true,
            })
        } else {
            // SAFETY: Close unacquired mutex handle immediately.
            unsafe {
                let _ = CloseHandle(mutex);
            }
            Err(AgyError::new(
                "INPUT_BUSY",
                "Another computer-use instance is operating the desktop. No new input was sent.",
            ))
        }
    }
}

impl Drop for InputLease {
    fn drop(&mut self) {
        if !self.mutex.is_invalid() && !self.mutex.0.is_null() {
            // SAFETY: Releases mutex on the owning thread and closes handle.
            unsafe {
                if self.acquired {
                    let _ = ReleaseMutex(self.mutex);
                    self.acquired = false;
                }
                let _ = CloseHandle(self.mutex);
            }
        }
    }
}

fn held_inputs() -> &'static Mutex<HashMap<String, INPUT>> {
    static HELD: OnceLock<Mutex<HashMap<String, INPUT>>> = OnceLock::new();
    HELD.get_or_init(|| Mutex::new(HashMap::new()))
}

fn owned_modifiers_cell() -> &'static Mutex<HashSet<u16>> {
    static OWNED: OnceLock<Mutex<HashSet<u16>>> = OnceLock::new();
    OWNED.get_or_init(|| Mutex::new(HashSet::new()))
}

pub fn release_owned_input() {
    let items: Vec<INPUT> = if let Ok(mut map) = held_inputs().lock() {
        map.drain().map(|(_, v)| v).collect()
    } else {
        Vec::new()
    };
    for item in items {
        // SAFETY: Sends a single key-up or mouse-button-up `INPUT` struct to release owned input.
        unsafe {
            let _ = SendInput(&[item], size_of::<INPUT>() as i32);
        }
    }
}

fn send_inputs_tracked<C>(events: &mut [INPUT], check_stop: &mut C) -> AgyResult<u32>
where
    C: FnMut() -> AgyResult<()>,
{
    let has_press = events.iter().any(|e| {
        if e.r#type == INPUT_KEYBOARD {
            // SAFETY: `e.r#type == INPUT_KEYBOARD` selects the `ki` union field.
            let flags = unsafe { e.Anonymous.ki.dwFlags.0 };
            (flags & KEYEVENTF_KEYUP.0) == 0
        } else {
            // SAFETY: `e.r#type == INPUT_MOUSE` selects the `mi` union field.
            let flags = unsafe { e.Anonymous.mi.dwFlags.0 };
            (flags
                & (MOUSEEVENTF_LEFTDOWN.0
                    | MOUSEEVENTF_RIGHTDOWN.0
                    | MOUSEEVENTF_MIDDLEDOWN.0
                    | MOUSEEVENTF_WHEEL.0
                    | MOUSEEVENTF_HWHEEL.0
                    | MOUSEEVENTF_MOVE.0))
                != 0
        }
    });
    if has_press {
        check_stop()?;
    }

    if let Ok(mut held) = held_inputs().lock() {
        for e in events.iter_mut() {
            if e.r#type == INPUT_KEYBOARD {
                // SAFETY: `e.r#type == INPUT_KEYBOARD` selects `ki`.
                unsafe {
                    e.Anonymous.ki.dwExtraInfo = INPUT_TAG;
                    let key = e.Anonymous.ki;
                    let id = format!(
                        "key:{}:{}:{}",
                        key.wVk.0,
                        key.wScan,
                        key.dwFlags.0 & !KEYEVENTF_KEYUP.0
                    );
                    if (key.dwFlags.0 & KEYEVENTF_KEYUP.0) == 0 {
                        let mut rel = *e;
                        rel.Anonymous.ki.dwFlags |= KEYEVENTF_KEYUP;
                        held.insert(id, rel);
                    }
                }
            } else {
                // SAFETY: `e.r#type == INPUT_MOUSE` selects `mi`.
                unsafe {
                    e.Anonymous.mi.dwExtraInfo = INPUT_TAG;
                    let flags = e.Anonymous.mi.dwFlags.0;
                    for down in [2u32, 8u32, 32u32] {
                        if (flags & down) != 0 {
                            let mut rel = *e;
                            rel.Anonymous.mi.dwFlags = MOUSE_EVENT_FLAGS(down * 2);
                            held.insert(format!("mouse:{down}"), rel);
                        }
                    }
                }
            }
        }
    }

    // SAFETY: `events` is a valid slice of `INPUT` structs with exact `size_of::<INPUT>()`.
    let sent = unsafe { SendInput(events, size_of::<INPUT>() as i32) };

    if let Ok(mut held) = held_inputs().lock() {
        for e in events.iter().take(sent as usize) {
            if e.r#type == INPUT_KEYBOARD {
                // SAFETY: `e.r#type == INPUT_KEYBOARD` selects `ki`.
                unsafe {
                    let key = e.Anonymous.ki;
                    if (key.dwFlags.0 & KEYEVENTF_KEYUP.0) != 0 {
                        let id = format!(
                            "key:{}:{}:{}",
                            key.wVk.0,
                            key.wScan,
                            key.dwFlags.0 & !KEYEVENTF_KEYUP.0
                        );
                        held.remove(&id);
                    }
                }
            } else {
                // SAFETY: `e.r#type == INPUT_MOUSE` selects `mi`.
                unsafe {
                    let flags = e.Anonymous.mi.dwFlags.0;
                    for down in [2u32, 8u32, 32u32] {
                        if (flags & (down * 2)) != 0 {
                            held.remove(&format!("mouse:{down}"));
                        }
                    }
                }
            }
        }
    }

    Ok(sent)
}

fn send_checked<C>(events: &mut [INPUT], check_stop: &mut C) -> AgyResult<()>
where
    C: FnMut() -> AgyResult<()>,
{
    let expected = events.len() as u32;
    let sent = send_inputs_tracked(events, check_stop)?;
    if sent != expected {
        return Err(AgyError::with_details(
            "INPUT_UNKNOWN",
            "Input may have been partially delivered. Read the live UI before retrying.",
            json!({ "delivery": "unknown" }),
        ));
    }
    Ok(())
}

fn send_unconditional_release(mut event: INPUT) {
    let mut noop = || Ok(());
    let _ = send_inputs_tracked(std::slice::from_mut(&mut event), &mut noop);
}

fn make_key_input(vk: u16, up: bool, extended: bool) -> INPUT {
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    if extended || matches!(vk, 0x5B..=0x5D) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: INPUT_TAG,
            },
        },
    }
}

fn make_mouse_input(x: i32, y: i32, flags: MOUSE_EVENT_FLAGS, data: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: x,
                dy: y,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: INPUT_TAG,
            },
        },
    }
}

pub fn require_released_modifiers() -> AgyResult<()> {
    let owned = owned_modifiers_cell()
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default();
    for key in [0x10u16, 0x11, 0x12, 0x5B, 0x5C] {
        if !owned.contains(&key) {
            // SAFETY: `GetAsyncKeyState` is a pure Win32 key-state check.
            let state = unsafe { GetAsyncKeyState(key as i32) } as u16;
            if (state & 0x8000) != 0 {
                return Err(AgyError::new(
                    "INPUT_BUSY",
                    "A modifier is currently held by the user or another application. No input was sent.",
                ));
            }
        }
    }
    Ok(())
}

pub fn validate_pointer_modifiers(args: &Value) -> AgyResult<Vec<u16>> {
    let Some(values) = args.get("modifiers") else {
        return Ok(Vec::new());
    };
    let Some(arr) = values.as_array() else {
        return Err(AgyError::invalid_argument("modifiers must be an array."));
    };
    let mut keys = Vec::with_capacity(arr.len());
    for v in arr {
        let vk = match v.as_str() {
            Some("ctrl") => 0x11u16,
            Some("alt") => 0x12u16,
            Some("shift") => 0x10u16,
            Some("win") => 0x5Bu16,
            _ => return Err(AgyError::invalid_argument("Unknown pointer modifier.")),
        };
        if keys.contains(&vk) {
            return Err(AgyError::invalid_argument(
                "Pointer modifiers must be unique.",
            ));
        }
        keys.push(vk);
    }
    Ok(keys)
}

pub fn with_pointer_modifiers<C, F>(args: &Value, check_stop: &mut C, gesture: F) -> AgyResult<()>
where
    C: FnMut() -> AgyResult<()>,
    F: FnOnce(&mut C) -> AgyResult<()>,
{
    let keys = validate_pointer_modifiers(args)?;
    require_released_modifiers()?;
    let mut held = Vec::with_capacity(keys.len());
    if let Ok(mut owned) = owned_modifiers_cell().lock() {
        owned.clear();
    }

    struct ModReleaseGuard {
        held: Vec<u16>,
    }
    impl Drop for ModReleaseGuard {
        fn drop(&mut self) {
            for &vk in self.held.iter().rev() {
                send_unconditional_release(make_key_input(vk, true, false));
            }
            if let Ok(mut owned) = owned_modifiers_cell().lock() {
                owned.clear();
            }
        }
    }

    let mut guard = ModReleaseGuard {
        held: Vec::with_capacity(keys.len()),
    };
    for vk in keys {
        guard.held.push(vk);
        held.push(vk);
        if let Ok(mut owned) = owned_modifiers_cell().lock() {
            owned.insert(vk);
        }
        let mut down = [make_key_input(vk, false, false)];
        send_checked(&mut down, check_stop)?;
    }
    gesture(check_stop)
}

pub fn position_pointer<C>(x: i32, y: i32, check_stop: &mut C) -> AgyResult<()>
where
    C: FnMut() -> AgyResult<()>,
{
    let mut clip = RECT::default();
    // SAFETY: Valid `RECT` pointer.
    if unsafe { GetClipCursor(&mut clip) }.is_ok() {
        let cr = WinRect::from(clip);
        if !cr.contains_pt(x, y) {
            return Err(AgyError::new(
                "INPUT_CLIPPED",
                "The requested point is outside the current OS cursor clip. No click was sent.",
            ));
        }
    }
    let vs = virtual_screen_rect();
    if vs.width() <= 0
        || vs.height() <= 0
        || x < vs.left
        || (x as i64) >= (vs.left as i64) + (vs.width() as i64)
        || y < vs.top
        || (y as i64) >= (vs.top as i64) + (vs.height() as i64)
    {
        return Err(AgyError::new(
            "INPUT_CLIPPED",
            "Point is outside the virtual desktop. No input was sent.",
        ));
    }

    let w = vs.width() as i64;
    let h = vs.height() as i64;
    let norm_x = (((x as i64 - vs.left as i64) * 65536) / w + 32768 / w).clamp(0, 65535) as i32;
    let norm_y = (((y as i64 - vs.top as i64) * 65536) / h + 32768 / h).clamp(0, 65535) as i32;

    // Also call SetPhysicalCursorPos as fallback on DPI-virtualized multi-monitor setups after SendInput
    let mut move_ev = [make_mouse_input(
        norm_x,
        norm_y,
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        0,
    )];
    send_checked(&mut move_ev, check_stop)?;

    let mut actual = POINT::default();
    // SAFETY: Valid `POINT` output struct.
    let got_pos = unsafe { GetPhysicalCursorPos(&mut actual) }.is_ok();
    if !got_pos || (actual.x - x).abs() > 1 || (actual.y - y).abs() > 1 {
        // One direct SetPhysicalCursorPos attempt in case virtual desk rounding shifted by 2px
        // SAFETY: Valid integer screen coordinates already checked against clip and virtual screen.
        unsafe {
            let _ = SetPhysicalCursorPos(x, y);
        }
        let got_pos2 = unsafe { GetPhysicalCursorPos(&mut actual) }.is_ok();
        if !got_pos2 || (actual.x - x).abs() > 1 || (actual.y - y).abs() > 1 {
            return Err(AgyError::new(
                "INPUT_POSITION_CHANGED",
                "The physical pointer did not reach the requested point. No click was sent.",
            ));
        }
    }
    Ok(())
}

pub fn click_at<C, D>(
    x: i32,
    y: i32,
    button: &str,
    count: i32,
    check_stop: &mut C,
    mut delay_ms: D,
) -> AgyResult<()>
where
    C: FnMut() -> AgyResult<()>,
    D: FnMut(u64) -> AgyResult<()>,
{
    if !matches!(button, "left" | "right" | "middle") || !(1..=3).contains(&count) {
        return Err(AgyError::invalid_argument(
            "Invalid mouse button or click count.",
        ));
    }
    require_released_modifiers()?;
    position_pointer(x, y, check_stop)?;

    let (down_flag, up_flag) = match button {
        "left" => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        _ => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
    };
    // SAFETY: Pure Win32 system setting query.
    let dbl_time = unsafe { GetDoubleClickTime() };
    let inter_click_ms = (dbl_time / 8).clamp(16, 32) as u64;

    for idx in 0..count {
        if idx > 0 {
            delay_ms(inter_click_ms)?;
            let mut actual = POINT::default();
            // SAFETY: valid POINT out parameter. Do not follow a moved cursor.
            if unsafe { GetPhysicalCursorPos(&mut actual) }.is_err()
                || actual.x.abs_diff(x) > 1
                || actual.y.abs_diff(y) > 1
            {
                return Err(AgyError::with_details(
                    "INPUT_POSITION_CHANGED",
                    "Pointer moved between clicks. Remaining clicks cancelled.",
                    json!({ "delivery": "unknown", "completed_clicks": idx }),
                ));
            }
        }
        // Keep one stop check per click, and enqueue down/up together so the
        // scheduler cannot stretch the press or interleave a cursor move.
        let up = make_mouse_input(0, 0, up_flag, 0);
        let mut pair = [make_mouse_input(0, 0, down_flag, 0), up];
        if send_inputs_tracked(&mut pair, check_stop)? != 2 {
            // Tracking registers the press before SendInput. Always unwind
            // incomplete delivery and never retry via UIA.
            send_unconditional_release(up);
            return Err(AgyError::with_details(
                "INPUT_UNKNOWN",
                "Click may have been partially delivered. Read the live UI before retrying.",
                json!({ "delivery": "unknown" }),
            ));
        }
    }
    Ok(())
}

pub fn wheel_at<C>(
    x: i32,
    y: i32,
    vertical: i32,
    horizontal: i32,
    check_stop: &mut C,
) -> AgyResult<()>
where
    C: FnMut() -> AgyResult<()>,
{
    require_released_modifiers()?;
    position_pointer(x, y, check_stop)?;
    if vertical != 0 {
        let mut ev = [make_mouse_input(0, 0, MOUSEEVENTF_WHEEL, vertical as u32)];
        send_checked(&mut ev, check_stop)?;
    }
    if horizontal != 0 {
        let mut ev = [make_mouse_input(
            0,
            0,
            MOUSEEVENTF_HWHEEL,
            horizontal as u32,
        )];
        send_checked(&mut ev, check_stop)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn drag_between<C, S, D, P>(
    from: WinPoint,
    to: WinPoint,
    duration_ms: i32,
    drop_delay_ms: i32,
    mut still_target: S,
    check_stop: &mut C,
    mut delay_ms: D,
    mut pulse_fn: P,
) -> AgyResult<()>
where
    C: FnMut() -> AgyResult<()>,
    S: FnMut() -> bool,
    D: FnMut(u64),
    P: FnMut(i32, i32),
{
    require_released_modifiers()?;
    position_pointer(from.x, from.y, check_stop)?;
    pulse_fn(from.x, from.y);

    struct LeftUpGuard;
    impl Drop for LeftUpGuard {
        fn drop(&mut self) {
            send_unconditional_release(make_mouse_input(0, 0, MOUSEEVENTF_LEFTUP, 0));
        }
    }
    let _up = LeftUpGuard;
    let mut down = [make_mouse_input(0, 0, MOUSEEVENTF_LEFTDOWN, 0)];
    send_checked(&mut down, check_stop)?;

    let steps = (duration_ms / 16).clamp(5, 100);
    let step_sleep = (duration_ms / steps).max(1) as u64;
    for step in 1..=steps {
        if !still_target() {
            return Err(AgyError::new(
                "FOCUS_CHANGED",
                "Focus changed during drag; the button was released. Read current UI.",
            ));
        }
        let x = from.x + (to.x - from.x) * step / steps;
        let y = from.y + (to.y - from.y) * step / steps;
        position_pointer(x, y, check_stop)?;
        delay_ms(step_sleep);
    }

    let dwell = Instant::now();
    while (dwell.elapsed().as_millis() as i32) < drop_delay_ms {
        if !still_target() {
            return Err(AgyError::new(
                "FOCUS_CHANGED",
                "The drag context changed over the destination; the button was released.",
            ));
        }
        delay_ms(20);
    }
    pulse_fn(to.x, to.y);
    Ok(())
}

pub fn type_text<C>(text: &str, check_stop: &mut C) -> AgyResult<()>
where
    C: FnMut() -> AgyResult<()>,
{
    require_released_modifiers()?;
    let mut events = Vec::with_capacity(text.len() * 2);
    for unit in text.encode_utf16() {
        events.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE,
                    time: 0,
                    dwExtraInfo: INPUT_TAG,
                },
            },
        });
        events.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: INPUT_TAG,
                },
            },
        });
    }
    for chunk in events.chunks_mut(32) {
        let sent = send_inputs_tracked(chunk, check_stop)?;
        if sent != chunk.len() as u32 {
            return Err(AgyError::new(
                "INPUT_UNKNOWN",
                "Text input may have been partially delivered. Read the field before retrying.",
            ));
        }
    }
    Ok(())
}

pub fn parse_chord(chord: &str) -> AgyResult<(Vec<u16>, u16)> {
    let tokens: Vec<&str> = chord.split('+').map(str::trim).collect();
    if tokens.is_empty() || tokens.iter().any(|t| t.is_empty()) || tokens.len() > 5 {
        return Err(AgyError::invalid_argument(
            "Use a chord such as Ctrl+Shift+S or a single key.",
        ));
    }

    let mut modifiers = Vec::new();
    for &tok in &tokens[..tokens.len() - 1] {
        let m = match tok.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => 0x11u16,
            "alt" | "option" => 0x12u16,
            "shift" => 0x10u16,
            "win" | "windows" | "cmd" | "command" | "super" | "meta" => 0x5Bu16,
            _ => {
                return Err(AgyError::invalid_argument(
                    "Chord contains an unknown or repeated modifier.",
                ))
            }
        };
        if modifiers.contains(&m) {
            return Err(AgyError::invalid_argument(
                "Chord contains an unknown or repeated modifier.",
            ));
        }
        modifiers.push(m);
    }

    let key_tok = tokens[tokens.len() - 1];
    let key: u16 = if key_tok.len() == 1 && key_tok.as_bytes()[0].is_ascii_alphanumeric() {
        key_tok.as_bytes()[0].to_ascii_uppercase() as u16
    } else if (key_tok.starts_with('F') || key_tok.starts_with('f'))
        && key_tok[1..]
            .parse::<u16>()
            .ok()
            .is_some_and(|n| (1..=24).contains(&n))
    {
        let n: u16 = key_tok[1..].parse().unwrap_or(1);
        0x70 + n - 1
    } else {
        match key_tok.to_ascii_lowercase().as_str() {
            "enter" | "return" => 0x0D,
            "tab" => 0x09,
            "escape" | "esc" => 0x1B,
            "up" => 0x26,
            "down" => 0x28,
            "left" => 0x25,
            "right" => 0x27,
            "space" => 0x20,
            "backspace" => 0x08,
            "delete" => 0x2E,
            "insert" => 0x2D,
            "home" => 0x24,
            "end" => 0x23,
            "pageup" => 0x21,
            "pagedown" => 0x22,
            "win" | "windows" | "cmd" | "meta" => 0x5B,
            "apps" => 0x5D,
            "plus" => 0xBB,
            "minus" => 0xBD,
            "comma" => 0xBC,
            "period" => 0xBE,
            _ => {
                return Err(AgyError::invalid_argument(
                    "Unsupported key. Use letters, digits, F1-F24 or a documented named key.",
                ))
            }
        }
    };

    if modifiers.is_empty() && key_tok.len() == 1 && key_tok.as_bytes()[0].is_ascii_uppercase() {
        modifiers.push(0x10);
    }
    Ok((modifiers, key))
}

pub fn validate_chord(chord: &str, force: bool) -> AgyResult<(Vec<u16>, u16)> {
    let (modifiers, key) = parse_chord(chord)?;
    let ctrl = modifiers.contains(&0x11);
    let alt = modifiers.contains(&0x12);
    let win = modifiers.contains(&0x5B);
    let shift = modifiers.contains(&0x10);

    if ctrl && alt && key == 0x2E {
        return Err(AgyError::new(
            "ACTION_UNSUPPORTED",
            "Windows secure attention cannot be synthesized. No input was sent.",
        ));
    }
    let system = (alt && matches!(key, 0x73 | 0x09))
        || (win && matches!(key, 0x4C | 0x44 | 0x52 | 0x58 | 0x45))
        || (ctrl && shift && key == 0x1B);
    if system && !force {
        return Err(AgyError::new(
            "SYSTEM_SHORTCUT",
            "This chord affects the desktop or app lifecycle. Use force only when that effect is intended. No input was sent.",
        ));
    }
    Ok((modifiers, key))
}

pub fn key_chord<C, D>(
    chord: &str,
    force: bool,
    check_stop: &mut C,
    mut delay_ms: D,
) -> AgyResult<()>
where
    C: FnMut() -> AgyResult<()>,
    D: FnMut(u64),
{
    let (modifiers, key) = validate_chord(chord, force)?;
    require_released_modifiers()?;
    let is_nav = (0x21..=0x2E).contains(&key);

    struct ChordReleaseGuard {
        held: Vec<u16>,
        key: Option<(u16, bool)>,
    }
    impl Drop for ChordReleaseGuard {
        fn drop(&mut self) {
            if let Some((k, nav)) = self.key.take() {
                send_unconditional_release(make_key_input(k, true, nav));
            }
            for &m in self.held.iter().rev() {
                send_unconditional_release(make_key_input(m, true, false));
            }
        }
    }

    let mut guard = ChordReleaseGuard {
        held: Vec::with_capacity(modifiers.len()),
        key: None,
    };
    for m in modifiers {
        guard.held.push(m);
        let mut down = [make_key_input(m, false, false)];
        send_checked(&mut down, check_stop)?;
    }
    guard.key = Some((key, is_nav));
    let mut key_down = [make_key_input(key, false, is_nav)];
    send_checked(&mut key_down, check_stop)?;
    delay_ms(30);
    Ok(())
}

pub struct LaunchedProcess {
    handle: HANDLE,
    pub pid: u32,
    pub started_ticks: i64,
}

impl LaunchedProcess {
    pub fn has_exited(&self) -> bool {
        let mut code = 0u32;
        // SAFETY: `self.handle` is an open process handle owned by `LaunchedProcess`.
        unsafe {
            GetExitCodeProcess(self.handle, &mut code).is_err() || code != STILL_ACTIVE.0 as u32
        }
    }
}

impl Drop for LaunchedProcess {
    fn drop(&mut self) {
        if !self.handle.is_invalid() && !self.handle.0.is_null() {
            // SAFETY: Closes owned process handle once.
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

fn quote_win32_arg(value: &str) -> String {
    let mut result = String::with_capacity(value.len() + 2);
    result.push('"');
    let mut slashes = 0usize;
    for ch in value.chars() {
        if ch == '\\' {
            slashes += 1;
            continue;
        }
        let repeat = if ch == '"' { slashes * 2 + 1 } else { slashes };
        for _ in 0..repeat {
            result.push('\\');
        }
        result.push(ch);
        slashes = 0;
    }
    for _ in 0..(slashes * 2) {
        result.push('\\');
    }
    result.push('"');
    result
}

fn is_pe_console_subsystem(exe_path: &str) -> bool {
    let Ok(mut f) = std::fs::File::open(exe_path) else {
        return false;
    };
    let mut buf = [0u8; 1024];
    let Ok(n) = f.read(&mut buf) else {
        return false;
    };
    if n < 0x40 || &buf[0..2] != b"MZ" {
        return false;
    }
    let pe_off = u32::from_le_bytes([buf[0x3C], buf[0x3D], buf[0x3E], buf[0x3F]]) as usize;
    // PE signature (4) + COFF FileHeader (20) + OptionalHeader Subsystem offset (68) = pe_off + 92
    if pe_off + 94 > n || &buf[pe_off..pe_off + 4] != b"PE\0\0" {
        return false;
    }
    let subsystem = u16::from_le_bytes([buf[pe_off + 92], buf[pe_off + 93]]);
    subsystem == 3 // IMAGE_SUBSYSTEM_WINDOWS_CUI
}

pub fn launch_application(
    executable: &str,
    args: &[String],
    cwd: Option<&str>,
    env_overrides: Option<&HashMap<String, String>>,
) -> AgyResult<LaunchedProcess> {
    let is_console = is_pe_console_subsystem(executable);
    let attr_count: u32 = if is_console { 1 } else { 2 };

    let mut attr_size = 0usize;
    // SAFETY: Queries required byte size for `LPPROC_THREAD_ATTRIBUTE_LIST`.
    unsafe {
        let _ = InitializeProcThreadAttributeList(
            LPPROC_THREAD_ATTRIBUTE_LIST::default(),
            attr_count,
            0,
            &mut attr_size,
        );
    }
    if attr_size == 0 {
        return Err(AgyError::new(
            "DESKTOP_ERROR",
            "Could not size process attribute list.",
        ));
    }
    let mut attr_buf = vec![0u8; attr_size];
    let attr_list = LPPROC_THREAD_ATTRIBUTE_LIST(attr_buf.as_mut_ptr().cast::<c_void>());
    // SAFETY: `attr_buf` is allocated to exact `attr_size` returned by Windows.
    unsafe {
        InitializeProcThreadAttributeList(attr_list, attr_count, 0, &mut attr_size)
            .map_err(|e| AgyError::new("DESKTOP_ERROR", format!("Attribute init failed: {e}")))?;
    }

    struct AttrListGuard(LPPROC_THREAD_ATTRIBUTE_LIST);
    impl Drop for AttrListGuard {
        fn drop(&mut self) {
            // SAFETY: Paired with successful `InitializeProcThreadAttributeList`.
            unsafe {
                DeleteProcThreadAttributeList(self.0);
            }
        }
    }
    let _attr_guard = AttrListGuard(attr_list);

    let mut policy: u32 = 1; // PROCESS_CREATION_MITIGATION_POLICY_FORCE_RELOCATE_IMAGES_ALWAYS_ON_REQ / handle policy matching C#
                             // SAFETY: `policy` lives on the stack until `CreateProcessW` finishes.
    unsafe {
        UpdateProcThreadAttribute(
            attr_list,
            0,
            PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY as usize,
            Some((&mut policy as *mut u32).cast::<c_void>()),
            size_of::<u32>(),
            None,
            None,
        )
        .map_err(|e| AgyError::new("DESKTOP_ERROR", format!("Mitigation attribute failed: {e}")))?;
    }

    let mut nul_guard: Option<HandleGuard> = None;
    let mut inherited_handle;
    let mut startup = STARTUPINFOEXW {
        StartupInfo: STARTUPINFOW {
            cb: size_of::<STARTUPINFOEXW>() as u32,
            ..Default::default()
        },
        lpAttributeList: attr_list,
    };

    if !is_console {
        let sec = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: ptr::null_mut(),
            bInheritHandle: BOOL(1),
        };
        let nul_wide: Vec<u16> = "NUL\0".encode_utf16().collect();
        // SAFETY: Opens standard inheritable `NUL` sink so GUI child stdout/stderr never touch MCP transport.
        let sink = unsafe {
            CreateFileW(
                PCWSTR(nul_wide.as_ptr()),
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                Some(&sec),
                OPEN_EXISTING,
                windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        }
        .map_err(|e| AgyError::new("DESKTOP_ERROR", format!("Could not open NUL sink: {e}")))?;
        inherited_handle = sink;
        nul_guard = Some(HandleGuard(sink));

        // SAFETY: `inherited_handle` remains alive on the stack through `CreateProcessW`.
        unsafe {
            UpdateProcThreadAttribute(
                attr_list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some((&mut inherited_handle as *mut HANDLE).cast::<c_void>()),
                size_of::<HANDLE>(),
                None,
                None,
            )
            .map_err(|e| {
                AgyError::new(
                    "DESKTOP_ERROR",
                    format!("Handle list attribute failed: {e}"),
                )
            })?;
        }
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = sink;
        startup.StartupInfo.hStdOutput = sink;
        startup.StartupInfo.hStdError = sink;
    }

    // Build sorted environment block (inheriting current env + overrides)
    let mut env_map: Vec<(String, String)> = std::env::vars().collect();
    if let Some(overrides) = env_overrides {
        for (k, v) in overrides {
            if let Some(existing) = env_map
                .iter_mut()
                .find(|(ek, _)| ek.eq_ignore_ascii_case(k))
            {
                existing.1 = v.clone();
            } else {
                env_map.push((k.clone(), v.clone()));
            }
        }
    }
    env_map.sort_by_key(|a| a.0.to_ascii_lowercase());
    let mut env_block: Vec<u16> = Vec::new();
    for (k, v) in env_map {
        env_block.extend(k.encode_utf16());
        env_block.push(b'=' as u16);
        env_block.extend(v.encode_utf16());
        env_block.push(0);
    }
    env_block.push(0);

    let mut cmd_str = quote_win32_arg(executable);
    if !args.is_empty() {
        cmd_str.push(' ');
        let quoted_args: Vec<String> = args.iter().map(|a| quote_win32_arg(a)).collect();
        cmd_str.push_str(&quoted_args.join(" "));
    }
    let app_wide: Vec<u16> = executable
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut cmd_wide: Vec<u16> = cmd_str.encode_utf16().chain(std::iter::once(0)).collect();
    let cwd_wide: Option<Vec<u16>> =
        cwd.map(|d| d.encode_utf16().chain(std::iter::once(0)).collect());

    let mut flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT;
    if is_console {
        flags |= CREATE_NEW_CONSOLE;
    }

    let mut proc_info = PROCESS_INFORMATION::default();
    // SAFETY: All wide strings, environment block, and `STARTUPINFOEXW` pointers remain valid for `CreateProcessW`.
    unsafe {
        CreateProcessW(
            PCWSTR(app_wide.as_ptr()),
            PWSTR(cmd_wide.as_mut_ptr()),
            None,
            None,
            !is_console,
            flags,
            Some(env_block.as_ptr().cast::<c_void>()),
            cwd_wide
                .as_ref()
                .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
            &startup.StartupInfo,
            &mut proc_info,
        )
        .map_err(|e| AgyError::new("DESKTOP_ERROR", format!("Process launch failed: {e}")))?;
        let _ = CloseHandle(proc_info.hThread);
    }
    drop(nul_guard);

    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: `proc_info.hProcess` was just created by `CreateProcessW`.
    if unsafe {
        GetProcessTimes(
            proc_info.hProcess,
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    }
    .is_err()
    {
        // SAFETY: Closes handle before returning `LAUNCH_UNKNOWN`.
        unsafe {
            let _ = CloseHandle(proc_info.hProcess);
        }
        return Err(AgyError::new(
            "LAUNCH_UNKNOWN",
            "Process started but its generation could not be read. Inspect before launching again.",
        ));
    }

    Ok(LaunchedProcess {
        handle: proc_info.hProcess,
        pid: proc_info.dwProcessId,
        started_ticks: filetime_to_dotnet_ticks(created),
    })
}

pub fn choose_cdp_port(requested: u16) -> AgyResult<u16> {
    let listener = TcpListener::bind(("127.0.0.1", requested)).map_err(|_| {
        AgyError::new(
            "CDP_PORT_IN_USE",
            "The requested loopback port is unavailable. No process was launched.",
        )
    })?;
    let port = listener
        .local_addr()
        .map_err(|_| {
            AgyError::new(
                "CDP_PORT_IN_USE",
                "Could not read bound loopback port. No process was launched.",
            )
        })?
        .port();
    Ok(port)
}

#[derive(Debug, Clone)]
pub struct PortListener {
    pub pid: u32,
    pub loopback: bool,
}

pub fn listening_port(port: u16) -> AgyResult<Vec<PortListener>> {
    let mut out = Vec::new();
    for family in [AF_INET.0 as u32, AF_INET6.0 as u32] {
        let mut size = 0u32;
        // SAFETY: Queries required buffer size for TCP listener ownership table.
        let _ = unsafe {
            GetExtendedTcpTable(
                None,
                &mut size,
                false,
                family,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if !(4..=1_048_576).contains(&size) {
            return Err(AgyError::new(
                "NETWORK_METADATA_UNAVAILABLE",
                "The bounded TCP ownership table is unavailable.",
            ));
        }
        let mut buf = vec![0u8; size as usize];
        // SAFETY: `buf` is allocated to `size` bytes.
        let rc = unsafe {
            GetExtendedTcpTable(
                Some(buf.as_mut_ptr().cast::<c_void>()),
                &mut size,
                false,
                family,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if rc != 0 {
            return Err(AgyError::new(
                "NETWORK_METADATA_UNAVAILABLE",
                "Windows could not verify TCP endpoint ownership.",
            ));
        }
        let count = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        let stride = if family == AF_INET.0 as u32 {
            24usize
        } else {
            56usize
        };
        if count.saturating_mul(stride) + 4 > buf.len() {
            return Err(AgyError::new(
                "NETWORK_METADATA_UNAVAILABLE",
                "Windows returned an invalid TCP table size.",
            ));
        }
        for idx in 0..count {
            let row = &buf[4 + idx * stride..4 + (idx + 1) * stride];
            let port_off = if family == AF_INET.0 as u32 { 8 } else { 20 };
            let actual_port = u16::from_be_bytes([row[port_off], row[port_off + 1]]);
            if actual_port != port {
                continue;
            }
            let (ip, pid) = if family == AF_INET.0 as u32 {
                let addr = Ipv4Addr::new(row[4], row[5], row[6], row[7]);
                let pid = u32::from_le_bytes([row[20], row[21], row[22], row[23]]);
                (IpAddr::V4(addr), pid)
            } else {
                let mut octets = [0u8; 16];
                octets.copy_from_slice(&row[0..16]);
                let addr = Ipv6Addr::from(octets);
                let pid = u32::from_le_bytes([row[52], row[53], row[54], row[55]]);
                (IpAddr::V6(addr), pid)
            };
            out.push(PortListener {
                pid,
                loopback: ip.is_loopback(),
            });
        }
    }
    Ok(out)
}

pub fn fetch_loopback_json(port: u16, path: &str) -> Option<Value> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(400)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(700)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(700)));
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).ok()?;

    let mut resp = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if resp.len() + n > 65536 {
                    return None;
                }
                resp.extend_from_slice(&chunk[..n]);
            }
            Err(_) => break,
        }
    }
    let text = std::str::from_utf8(&resp).ok()?;
    let body_idx = text.find("\r\n\r\n")?;
    let (headers, body) = text.split_at(body_idx + 4);
    if !headers.starts_with("HTTP/1.1 200") && !headers.starts_with("HTTP/1.0 200") {
        return None;
    }
    let trimmed = body.trim();
    // Handle chunked or plain JSON body
    if trimmed.starts_with('{') {
        serde_json::from_str(trimmed).ok()
    } else if let Some(brace_start) = trimmed.find('{') {
        let sub = &trimmed[brace_start..];
        let brace_end = sub.rfind('}')?;
        serde_json::from_str(&sub[..=brace_end]).ok()
    } else {
        None
    }
}

#[allow(dead_code)]
fn _assert_uninit_unused() {
    let _ = MaybeUninit::<u8>::uninit();
    let _ = thread::yield_now;
}
