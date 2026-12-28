use agy_protocol::{AgyError, AgyResult};
use serde_json::json;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use uuid::Uuid;
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HINSTANCE, LPARAM, LRESULT, WAIT_ABANDONED, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop,
    DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, HDESK, UOI_NAME,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, GetCurrentProcess, GetCurrentThread, GetCurrentThreadId,
    OpenProcessToken, ReleaseMutex, ResetEvent, SetEvent, SetThreadPriority, WaitForSingleObject,
    THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, PeekMessageW, PostThreadMessageW,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, MSG,
    MSLLHOOKSTRUCT, PM_NOREMOVE, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_LBUTTONDOWN,
    WM_MBUTTONDOWN, WM_QUIT, WM_RBUTTONDOWN, WM_SYSKEYDOWN,
};
use windows_core::{PCWSTR, PWSTR};

/// Tag stamped into `dwExtraInfo` by AGY's own `SendInput` events (`"AGYC"` = `0x41475943`)
/// so our low-level keyboard & mouse hooks distinguish AGY's synthetic input from physical user actions.
pub const INPUT_TAG: usize = 0x4147_5943;

pub const IDLE_HIDE_MS: u64 = 120;
pub const FADE_OUT_MS: u64 = 110;
pub const FLOW_HOLD_MS: u64 = 25_000;
pub const ARMED_AUTO_EXPIRE_MS: u64 = 60_000;

const STOP_REASON_NONE: u8 = 0;
const STOP_REASON_ESCAPE: u8 = 1;
const STOP_REASON_MOUSE_TAKEOVER: u8 = 2;
const STOP_REASON_API: u8 = 3;

#[inline]
fn encode_stop_reason(reason: &str) -> u8 {
    match reason {
        "physical_mouse_takeover" => STOP_REASON_MOUSE_TAKEOVER,
        "api" => STOP_REASON_API,
        _ => STOP_REASON_ESCAPE,
    }
}

#[inline]
fn decode_stop_reason(code: u8) -> &'static str {
    match code {
        STOP_REASON_MOUSE_TAKEOVER => "physical_mouse_takeover",
        STOP_REASON_API => "api",
        _ => "escape",
    }
}

/// Returns `.test.<32-hex>` when `AGY_DESKTOP_TEST_SCOPE` holds a 32-hex UUID (`Guid.TryParseExact(..., "N")`),
/// matching the strict protocol specification 1-to-1.
pub fn control_scope_suffix() -> String {
    let Ok(raw) = std::env::var("AGY_DESKTOP_TEST_SCOPE") else {
        return String::new();
    };
    let trimmed = raw.trim();
    if trimmed.len() == 32 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        if let Ok(u) = Uuid::parse_str(trimmed) {
            return format!(".test.{}", u.simple());
        }
    }
    String::new()
}

/// Resolves current Windows user SID string (falling back to `USERNAME`) for per-user named kernel objects.
pub fn current_user_sid_or_name() -> String {
    // SAFETY: Queries the current process token's `TOKEN_USER` SID and converts it with `ConvertSidToStringSidW`,
    // freeing the Win32 string buffer via `LocalFree` if allocated.
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_ok() {
            let mut needed = 0u32;
            let _ = GetTokenInformation(
                token,
                windows::Win32::Security::TokenUser,
                None,
                0,
                &mut needed,
            );
            if needed > 0 {
                let mut buf = vec![0u8; needed as usize];
                if GetTokenInformation(
                    token,
                    windows::Win32::Security::TokenUser,
                    Some(buf.as_mut_ptr() as *mut c_void),
                    needed,
                    &mut needed,
                )
                .is_ok()
                {
                    let token_user = &*(buf.as_ptr() as *const TOKEN_USER);
                    let mut sid_str = PWSTR::null();
                    if ConvertSidToStringSidW(token_user.User.Sid, &mut sid_str).is_ok()
                        && !sid_str.is_null()
                    {
                        let text = sid_str.to_string().unwrap_or_default();
                        let _ = windows::Win32::Foundation::LocalFree(
                            windows::Win32::Foundation::HLOCAL(sid_str.0 as *mut c_void),
                        );
                        let _ = CloseHandle(token);
                        if !text.is_empty() {
                            return text;
                        }
                    }
                }
            }
            let _ = CloseHandle(token);
        }
    }
    std::env::var("USERNAME").unwrap_or_else(|_| "DefaultUser".to_string())
}

fn desktop_name(desk: HDESK) -> Option<String> {
    if desk.0.is_null() {
        return None;
    }
    let mut buf = [0u16; 256];
    let mut needed = 0u32;
    // SAFETY: `buf` is a 512-byte stack buffer passed with its exact byte length to `GetUserObjectInformationW`.
    let ok = unsafe {
        GetUserObjectInformationW(
            HANDLE(desk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr() as *mut c_void),
            (buf.len() * 2) as u32,
            Some(&mut needed),
        )
    }
    .is_ok();
    if !ok {
        return None;
    }
    let nul = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..nul]))
}

/// Verifies that the active receiving input desktop is the interactive `"Default"` desktop
/// and matches our thread desktop (rejecting UAC secure desktops, lock screens, and service stations).
pub fn is_interactive_desktop() -> bool {
    // SAFETY: Opens the current input desktop with `DESKTOP_READOBJECTS`, reads desktop names, and closes `input`.
    unsafe {
        let Ok(input) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS)
        else {
            return false;
        };
        if input.0.is_null() {
            return false;
        }
        let thread_desk = GetThreadDesktop(GetCurrentThreadId()).unwrap_or_default();
        let current_name = desktop_name(thread_desk);
        let receiving_name = desktop_name(input);
        let _ = CloseDesktop(input);

        match (current_name, receiving_name) {
            (Some(cur), Some(rec)) => {
                cur.eq_ignore_ascii_case("Default") && cur.eq_ignore_ascii_case(&rec)
            }
            _ => false,
        }
    }
}

pub fn ensure_interactive_desktop() -> AgyResult<()> {
    if is_interactive_desktop() {
        Ok(())
    } else {
        Err(AgyError::new(
            "DESKTOP_UNAVAILABLE",
            "The default interactive desktop is unavailable, locked, or differs from the helper desktop.",
        ))
    }
}

/// Cross-process named mutex serializing desktop input across MCP/CLI helpers.
pub struct InputLease {
    mutex: HANDLE,
    acquired: bool,
}

// SAFETY: `InputLease` owns a Win32 mutex handle which can be closed; note `ReleaseMutex` must run on the acquiring thread,
// or if dropped on the same thread it releases cleanly.
unsafe impl Send for InputLease {}

impl InputLease {
    pub fn acquire() -> AgyResult<Self> {
        let name = format!(
            "Local\\AgyComputerUse.Input.{}{}\0",
            current_user_sid_or_name(),
            control_scope_suffix()
        );
        let wide: Vec<u16> = name.encode_utf16().collect();
        // SAFETY: `wide` is null-terminated UTF-16; `CreateMutexW` returns an owned kernel mutex handle.
        unsafe {
            let mutex = CreateMutexW(None, false, PCWSTR(wide.as_ptr())).map_err(|e| {
                AgyError::new(
                    "INPUT_BUSY",
                    format!("Could not open input lease mutex: {e}"),
                )
            })?;
            let wait = WaitForSingleObject(mutex, 1500);
            let acquired = wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED;
            if !acquired {
                let _ = CloseHandle(mutex);
                return Err(AgyError::new(
                    "INPUT_BUSY",
                    "Another computer-use instance is operating the desktop. No new input was sent.",
                ));
            }
            Ok(Self {
                mutex,
                acquired: true,
            })
        }
    }
}

impl Drop for InputLease {
    fn drop(&mut self) {
        // SAFETY: Releases and closes the owned Win32 mutex handle.
        unsafe {
            if self.acquired {
                let _ = ReleaseMutex(self.mutex);
                self.acquired = false;
            }
            if !self.mutex.0.is_null() {
                let _ = CloseHandle(self.mutex);
            }
        }
    }
}

type StopListener = Arc<dyn Fn(&str) + Send + Sync>;

struct HookThreadSlot {
    thread_id: u32,
    join: Option<JoinHandle<()>>,
}

/// Process-wide low-level safety state read lock-free by `WH_KEYBOARD_LL` and `WH_MOUSE_LL`.
pub struct SafetyController {
    epoch: Instant,
    scope_suffix: String,
    stop_event_raw: isize,
    paused: AtomicBool,
    stop_reason: AtomicU8,
    stop_notified: AtomicBool,
    owners: AtomicI32,
    task_active: AtomicBool,
    flow_latched: AtomicBool,
    suppress_screen_chrome: AtomicBool,
    last_armed_ms: AtomicU64,
    until_ms: AtomicU64,
    kb_hook_installed: AtomicBool,
    mouse_hook_installed: AtomicBool,
    wait_lock: Mutex<()>,
    wait_cv: Condvar,
    hook_thread: Mutex<Option<HookThreadSlot>>,
    listeners: RwLock<Vec<StopListener>>,
}

static GLOBAL_SAFETY: OnceLock<Arc<SafetyController>> = OnceLock::new();

impl SafetyController {
    pub fn global() -> &'static Arc<SafetyController> {
        GLOBAL_SAFETY.get_or_init(|| {
            let scope_suffix = control_scope_suffix();
            let evt_name = format!(
                "Local\\AgyComputerUse.Stopped.{}{}\0",
                current_user_sid_or_name(),
                scope_suffix
            );
            let wide: Vec<u16> = evt_name.encode_utf16().collect();
            // SAFETY: Creates/opens manual-reset named event for cross-process stop latching.
            let (evt_raw, already_set) = unsafe {
                match CreateEventW(None, true, false, PCWSTR(wide.as_ptr())) {
                    Ok(h) if !h.0.is_null() => {
                        let signaled = WaitForSingleObject(h, 0) == WAIT_OBJECT_0;
                        (h.0 as isize, signaled)
                    }
                    _ => (0, false),
                }
            };
            Arc::new(Self {
                epoch: Instant::now(),
                scope_suffix,
                stop_event_raw: evt_raw,
                paused: AtomicBool::new(already_set),
                stop_reason: AtomicU8::new(if already_set {
                    STOP_REASON_ESCAPE
                } else {
                    STOP_REASON_NONE
                }),
                stop_notified: AtomicBool::new(false),
                owners: AtomicI32::new(0),
                task_active: AtomicBool::new(false),
                flow_latched: AtomicBool::new(false),
                suppress_screen_chrome: AtomicBool::new(false),
                last_armed_ms: AtomicU64::new(0),
                until_ms: AtomicU64::new(0),
                kb_hook_installed: AtomicBool::new(false),
                mouse_hook_installed: AtomicBool::new(false),
                wait_lock: Mutex::new(()),
                wait_cv: Condvar::new(),
                hook_thread: Mutex::new(None),
                listeners: RwLock::new(Vec::new()),
            })
        })
    }

    #[inline]
    pub fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    #[inline]
    pub fn is_paused(&self) -> bool {
        if self.paused.load(Ordering::Acquire) {
            return true;
        }
        if self.stop_event_raw != 0 {
            // SAFETY: `self.stop_event_raw` is a live manual-reset `HANDLE` created in `global()`.
            let signaled = unsafe {
                WaitForSingleObject(HANDLE(self.stop_event_raw as *mut c_void), 0) == WAIT_OBJECT_0
            };
            if signaled {
                self.paused.store(true, Ordering::Release);
                let _ = self.stop_reason.compare_exchange(
                    STOP_REASON_NONE,
                    STOP_REASON_ESCAPE,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                return true;
            }
        }
        false
    }

    #[inline]
    pub fn stop_reason_str(&self) -> Option<&'static str> {
        if !self.is_paused() {
            None
        } else {
            Some(decode_stop_reason(self.stop_reason.load(Ordering::Acquire)))
        }
    }

    #[inline]
    pub fn is_flow_sustained(&self) -> bool {
        self.task_active.load(Ordering::Acquire)
            && self.flow_latched.load(Ordering::Acquire)
            && self
                .now_ms()
                .saturating_sub(self.last_armed_ms.load(Ordering::Acquire))
                < FLOW_HOLD_MS
    }

    #[inline]
    pub fn is_active(&self) -> bool {
        !self.is_paused()
            && (self.owners.load(Ordering::Acquire) > 0
                || self.is_flow_sustained()
                || self.now_ms() < self.until_ms.load(Ordering::Acquire))
    }

    #[inline]
    pub fn is_armed(&self) -> bool {
        !self.is_paused()
            && (self.is_active()
                || (self.task_active.load(Ordering::Acquire)
                    && self
                        .now_ms()
                        .saturating_sub(self.last_armed_ms.load(Ordering::Acquire))
                        < ARMED_AUTO_EXPIRE_MS))
    }

    #[inline]
    pub fn is_task_active(&self) -> bool {
        self.task_active.load(Ordering::Acquire) && !self.is_paused()
    }

    #[inline]
    pub fn is_screen_chrome_suppressed(&self) -> bool {
        self.suppress_screen_chrome.load(Ordering::Acquire)
    }

    #[inline]
    pub fn set_screen_chrome_suppressed(&self, suppressed: bool) {
        self.suppress_screen_chrome
            .store(suppressed, Ordering::Release);
    }

    #[inline]
    pub fn owners_count(&self) -> i32 {
        self.owners.load(Ordering::Acquire)
    }

    #[inline]
    pub fn is_mouse_hook_active(&self) -> bool {
        self.mouse_hook_installed.load(Ordering::Acquire)
    }

    pub fn add_stop_listener(&self, listener: StopListener) {
        if let Ok(mut list) = self.listeners.write() {
            list.push(listener);
        }
    }

    pub fn touch_armed(&self) {
        if self.task_active.load(Ordering::Acquire) {
            self.last_armed_ms.store(self.now_ms(), Ordering::Release);
        }
    }

    pub fn check(&self) -> AgyResult<()> {
        if self.is_paused() {
            let reason = self.stop_reason_str().unwrap_or("escape");
            let msg = if reason == "physical_mouse_takeover" {
                "Control was stopped because physical user mouse input took over. Inspect the UI; resume only after a new explicit user instruction."
            } else if reason == "api" {
                "Control is paused by a stop request. Resume only after a new explicit user instruction."
            } else {
                "Control is paused after Escape. Resume only after a new explicit user instruction."
            };
            return Err(AgyError::with_details(
                "USER_STOPPED",
                msg,
                json!({
                    "delivery": "unknown",
                    "stop_reason": reason,
                    "resume": "desktop_system control_resume"
                }),
            ));
        }
        Ok(())
    }

    pub fn delay(&self, milliseconds: u32) -> AgyResult<()> {
        self.check()?;
        if milliseconds == 0 {
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_millis(milliseconds as u64);
        let mut guard = self.wait_lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.is_paused() {
                drop(guard);
                return self.check();
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(());
            }
            let rem = (deadline - now).min(Duration::from_millis(25));
            let (g, _) = self
                .wait_cv
                .wait_timeout(guard, rem)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
    }

    pub fn start_task(&self) -> AgyResult<()> {
        self.check()?;
        self.ensure_hook_thread()?;
        self.last_armed_ms.store(self.now_ms(), Ordering::Release);
        self.task_active.store(true, Ordering::Release);
        Ok(())
    }

    pub fn end_task(&self) {
        self.task_active.store(false, Ordering::Release);
        self.flow_latched.store(false, Ordering::Release);
        self.suppress_screen_chrome.store(false, Ordering::Release);
        self.until_ms.store(0, Ordering::Release);
    }

    pub fn begin_owner(&self, virtual_cursor: bool) -> AgyResult<()> {
        self.check()?;
        self.ensure_hook_thread()?;
        let now = self.now_ms();
        self.last_armed_ms.store(now, Ordering::Release);
        self.suppress_screen_chrome
            .store(virtual_cursor, Ordering::Release);
        if self.task_active.load(Ordering::Acquire) {
            self.flow_latched.store(true, Ordering::Release);
        }
        self.owners.fetch_add(1, Ordering::AcqRel);
        self.until_ms.store(0, Ordering::Release);
        Ok(())
    }

    pub fn end_owner(&self) {
        let now = self.now_ms();
        self.last_armed_ms.store(now, Ordering::Release);
        let prev = self.owners.fetch_sub(1, Ordering::AcqRel);
        if prev <= 1 {
            self.owners.store(0, Ordering::Release);
            if !self.is_paused() && !self.is_flow_sustained() {
                self.until_ms
                    .store(now.saturating_add(IDLE_HIDE_MS), Ordering::Release);
            }
        }
    }

    pub fn trigger_stop(&self, reason: &str) {
        let code = encode_stop_reason(reason);
        if !self.paused.load(Ordering::Acquire) {
            self.stop_reason.store(code, Ordering::Release);
        } else {
            let _ = self.stop_reason.compare_exchange(
                STOP_REASON_NONE,
                code,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        self.task_active.store(false, Ordering::Release);
        self.flow_latched.store(false, Ordering::Release);
        self.suppress_screen_chrome.store(false, Ordering::Release);
        self.until_ms.store(0, Ordering::Release);
        self.paused.store(true, Ordering::Release);
        if self.stop_event_raw != 0 {
            // SAFETY: Signals the live manual-reset stop event handle.
            unsafe {
                let _ = SetEvent(HANDLE(self.stop_event_raw as *mut c_void));
            }
        }
        if let Ok(guard) = self.wait_lock.lock() {
            self.wait_cv.notify_all();
            drop(guard);
        }
        let first = !self.stop_notified.swap(true, Ordering::AcqRel);
        let reason_owned = decode_stop_reason(code);
        let listeners = self.listeners.read().map(|g| g.clone()).unwrap_or_default();
        if !listeners.is_empty() && first {
            thread::spawn(move || {
                for cb in listeners {
                    cb(reason_owned);
                }
            });
        }
    }

    pub fn preserve_stop(&self) {
        self.stop_reason
            .store(STOP_REASON_ESCAPE, Ordering::Release);
        self.paused.store(true, Ordering::Release);
        if self.stop_event_raw != 0 {
            // SAFETY: Signals the live manual-reset stop event handle.
            unsafe {
                let _ = SetEvent(HANDLE(self.stop_event_raw as *mut c_void));
            }
        }
    }

    pub fn resume(&self) {
        self.stop_reason.store(STOP_REASON_NONE, Ordering::Release);
        self.stop_notified.store(false, Ordering::Release);
        self.paused.store(false, Ordering::Release);
        if self.stop_event_raw != 0 {
            // SAFETY: Resets the live manual-reset stop event handle on explicit `control_resume`.
            unsafe {
                let _ = ResetEvent(HANDLE(self.stop_event_raw as *mut c_void));
            }
        }
    }

    pub fn ensure_hook_thread(&self) -> AgyResult<()> {
        self.check()?;
        let mut guard = self.hook_thread.lock().unwrap_or_else(|e| e.into_inner());
        if self.kb_hook_installed.load(Ordering::Acquire) {
            if let Some(slot) = guard.as_ref() {
                if slot.join.as_ref().is_some_and(|j| !j.is_finished()) {
                    return Ok(());
                }
            }
        }

        let ready_pair = Arc::new((Mutex::new(None::<Result<u32, AgyError>>), Condvar::new()));
        let ready_clone = Arc::clone(&ready_pair);
        let kb_flag_ptr = &self.kb_hook_installed as *const AtomicBool as usize;
        let ms_flag_ptr = &self.mouse_hook_installed as *const AtomicBool as usize;

        let join = thread::Builder::new()
            .name("AGY Escape hook".to_string())
            .spawn(move || {
                // SAFETY: Dedicated Win32 message-pump thread creating its message queue, installing
                // low-level `WH_KEYBOARD_LL` and `WH_MOUSE_LL` hooks, pumping messages until `WM_QUIT`,
                // and unhooking cleanly before exit.
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                    let tid = GetCurrentThreadId();
                    let mut dummy = MSG::default();
                    let _ = PeekMessageW(&mut dummy, None, 0, 0, PM_NOREMOVE);

                    let hmod = GetModuleHandleW(None).unwrap_or_default();
                    let hinst = HINSTANCE(hmod.0);
                    let kb_hook =
                        SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), hinst, 0);
                    let kb_hook: HHOOK = match kb_hook {
                        Ok(h) if !h.0.is_null() => h,
                        _ => {
                            let (lock, cv) = &*ready_clone;
                            if let Ok(mut st) = lock.lock() {
                                *st = Some(Err(AgyError::new(
                                    "STOP_HOOK_UNAVAILABLE",
                                    "Cannot register Escape stop. No new action was started.",
                                )));
                                cv.notify_all();
                            }
                            return;
                        }
                    };
                    let ms_hook =
                        SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), hinst, 0).ok();

                    let kb_flag = &*(kb_flag_ptr as *const AtomicBool);
                    let ms_flag = &*(ms_flag_ptr as *const AtomicBool);
                    kb_flag.store(true, Ordering::Release);
                    ms_flag.store(ms_hook.is_some_and(|h| !h.0.is_null()), Ordering::Release);

                    {
                        let (lock, cv) = &*ready_clone;
                        if let Ok(mut st) = lock.lock() {
                            *st = Some(Ok(tid));
                            cv.notify_all();
                        }
                    }

                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                        if msg.message == WM_QUIT {
                            break;
                        }
                        let _ = TranslateMessage(&msg);
                        let _ = DispatchMessageW(&msg);
                    }

                    if let Some(mh) = ms_hook {
                        if !mh.0.is_null() {
                            let _ = UnhookWindowsHookEx(mh);
                        }
                    }
                    let _ = UnhookWindowsHookEx(kb_hook);
                    kb_flag.store(false, Ordering::Release);
                    ms_flag.store(false, Ordering::Release);
                }
            })
            .map_err(|e| {
                AgyError::new(
                    "STOP_HOOK_UNAVAILABLE",
                    format!("Could not spawn Escape stop hook thread: {e}"),
                )
            })?;

        let (lock, cv) = &*ready_pair;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + Duration::from_millis(3000);
        while st.is_none() {
            let now = Instant::now();
            if now >= deadline {
                return Err(AgyError::new(
                    "STOP_HOOK_UNAVAILABLE",
                    "Timed out initializing Escape stop hook.",
                ));
            }
            let (next_st, _) = cv
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            st = next_st;
        }

        let outcome = st.take().ok_or_else(|| {
            AgyError::new(
                "STOP_HOOK_UNAVAILABLE",
                "Timed out initializing Escape stop hook.",
            )
        })?;
        match outcome {
            Ok(thread_id) => {
                *guard = Some(HookThreadSlot {
                    thread_id,
                    join: Some(join),
                });
                Ok(())
            }
            Err(err) => {
                let _ = join.join();
                Err(err)
            }
        }
    }

    pub fn stop_hook_thread(&self) {
        let slot = {
            let mut guard = self.hook_thread.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        if let Some(mut slot) = slot {
            if slot.thread_id != 0 {
                // SAFETY: Posts `WM_QUIT` to the hook message-pump thread we spawned.
                unsafe {
                    let _ = PostThreadMessageW(slot.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
                }
            }
            if let Some(j) = slot.join.take() {
                let _ = j.join();
            }
        }
    }
}

static LAST_TAKEOVER_DISPATCH_MS: AtomicU32 = AtomicU32::new(0);

unsafe extern "system" fn keyboard_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && lparam.0 != 0 {
        // SAFETY: For `code >= 0` in `WH_KEYBOARD_LL`, Windows guarantees `lparam` points to a valid `KBDLLHOOKSTRUCT`.
        let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let safety = SafetyController::global();
        let msg = wparam.0 as u32;
        if kb.vkCode == 0x1B
            && kb.dwExtraInfo != INPUT_TAG
            && (msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN)
            && safety.is_armed()
        {
            safety.trigger_stop("escape");
            return LRESULT(1);
        }
        if kb.dwExtraInfo == INPUT_TAG && safety.is_paused() && (kb.flags.0 & 0x80) == 0 {
            return LRESULT(1);
        }
    }
    // SAFETY: Forwards unhandled low-level keyboard hook event down the Win32 hook chain.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn mouse_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && lparam.0 != 0 {
        let msg = wparam.0 as u32;
        if msg == WM_LBUTTONDOWN || msg == WM_RBUTTONDOWN || msg == WM_MBUTTONDOWN {
            let safety = SafetyController::global();
            if safety.owners_count() > 0
                && !safety.is_screen_chrome_suppressed()
                && safety.scope_suffix.is_empty()
                && !safety.is_paused()
            {
                // SAFETY: For `code >= 0` in `WH_MOUSE_LL`, Windows guarantees `lparam` points to a valid `MSLLHOOKSTRUCT`.
                let ms = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
                // `LLMHF_INJECTED (0x01) | LLMHF_LOWER_IL_INJECTED (0x02)` == `0x03`
                if (ms.flags & 0x03) == 0 && ms.dwExtraInfo != INPUT_TAG {
                    let now_low = (safety.now_ms() & 0xFFFF_FFFF) as u32;
                    let prev = LAST_TAKEOVER_DISPATCH_MS.swap(now_low, Ordering::Relaxed);
                    if now_low.wrapping_sub(prev) > 50 || prev == 0 {
                        thread::spawn(|| {
                            SafetyController::global().trigger_stop("physical_mouse_takeover");
                        });
                    }
                }
            }
        }
    }
    // SAFETY: Forwards low-level mouse event immediately without stalling physical user clicks.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}
