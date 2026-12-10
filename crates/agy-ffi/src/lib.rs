use std::ffi::{c_char, c_int, c_uint, CStr, CString};
use std::panic::catch_unwind;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_PIPE_BUSY,
    GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows::Win32::Security::{EqualSid, GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING,
};
use windows::Win32::System::Pipes::{GetNamedPipeServerProcessId, WaitNamedPipeW};
use windows::Win32::System::Threading::{
    CreateEventW, CreateProcessW, GetCurrentProcess, OpenProcess, OpenProcessToken,
    WaitForSingleObject, CREATE_NO_WINDOW, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
    STARTF_USESHOWWINDOW, STARTUPINFOW,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

pub const AGY_ABI_VERSION: c_uint = 1;
pub const AGY_OK: c_int = 0;
pub const AGY_INVALID_ARGUMENT: c_int = 1;
pub const AGY_OUT_OF_MEMORY: c_int = 2;
pub const AGY_CONNECT_FAILED: c_int = 3;
pub const AGY_IO_UNKNOWN: c_int = 4;
pub const AGY_RESPONSE_TOO_LARGE: c_int = 5;

const MAX_HELPER_UTF16_LEN: usize = 30_000;
const MAX_PIPE_NAME_UTF16_LEN: usize = 120;
const MAX_METHOD_BYTES: usize = 32;
const MAX_PARAMS_BYTES: usize = 120_000;
const MAX_JSON_DEPTH: usize = 40;
const MAX_RESPONSE_CAPACITY: usize = 48 * 1024 * 1024;

static INITIALIZED: AtomicBool = AtomicBool::new(false);

#[expect(
    non_camel_case_types,
    reason = "Matches C ABI struct agy_client in ffi/agy_desktop.h"
)]
pub struct agy_client {
    helper: Vec<u16>,
    pipe_name: Vec<u16>,
    lock: Mutex<()>,
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

#[inline]
fn is_c_isspace(b: u8) -> bool {
    b == b' ' || matches!(b, 0x09..=0x0D)
}

impl<'a> JsonParser<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            depth: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && is_c_isspace(self.bytes[self.pos]) {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_string(&mut self) -> bool {
        if self.peek() != Some(b'"') {
            return false;
        }
        self.pos += 1;
        while let Some(b) = self.peek() {
            if b == b'"' {
                self.pos += 1;
                return true;
            }
            if b < 32 {
                return false;
            }
            self.pos += 1;
            if b == b'\\' {
                let Some(esc) = self.peek() else {
                    return false;
                };
                self.pos += 1;
                if esc == b'u' {
                    for _ in 0..4 {
                        let Some(hex) = self.peek() else {
                            return false;
                        };
                        if !hex.is_ascii_hexdigit() {
                            return false;
                        }
                        self.pos += 1;
                    }
                } else if !matches!(esc, b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') {
                    return false;
                }
            }
        }
        false
    }

    fn parse_value(&mut self) -> bool {
        self.skip_ws();
        self.depth += 1;
        if self.depth > MAX_JSON_DEPTH {
            self.depth -= 1;
            return false;
        }
        let ok = match self.peek() {
            Some(b'"') => self.parse_string(),
            Some(first @ (b'{' | b'[')) => {
                self.pos += 1;
                self.skip_ws();
                let end = if first == b'{' { b'}' } else { b']' };
                if self.peek() == Some(end) {
                    self.pos += 1;
                    true
                } else {
                    let mut valid = false;
                    loop {
                        if first == b'{' {
                            if !self.parse_string() {
                                break;
                            }
                            self.skip_ws();
                            if self.peek() != Some(b':') {
                                break;
                            }
                            self.pos += 1;
                        }
                        if !self.parse_value() {
                            break;
                        }
                        self.skip_ws();
                        if self.peek() == Some(end) {
                            self.pos += 1;
                            valid = true;
                            break;
                        }
                        if self.peek() != Some(b',') {
                            break;
                        }
                        self.pos += 1;
                        self.skip_ws();
                    }
                    valid
                }
            }
            Some(b't') => {
                if self.bytes[self.pos..].starts_with(b"true") {
                    self.pos += 4;
                    true
                } else {
                    false
                }
            }
            Some(b'f') => {
                if self.bytes[self.pos..].starts_with(b"false") {
                    self.pos += 5;
                    true
                } else {
                    false
                }
            }
            Some(b'n') => {
                if self.bytes[self.pos..].starts_with(b"null") {
                    self.pos += 4;
                    true
                } else {
                    false
                }
            }
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            _ => false,
        };
        self.depth -= 1;
        ok
    }

    fn parse_number(&mut self) -> bool {
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
            }
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    self.pos += 1;
                }
            }
            _ => return false,
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !self.peek().is_some_and(|c| c.is_ascii_digit()) {
                return false;
            }
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !self.peek().is_some_and(|c| c.is_ascii_digit()) {
                return false;
            }
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        true
    }
}

pub fn compact_json_object(json: &str) -> Option<String> {
    let bytes = json.as_bytes();
    if bytes.len() > MAX_PARAMS_BYTES {
        return None;
    }
    let mut parser = JsonParser::new(bytes);
    parser.skip_ws();
    if parser.peek() != Some(b'{') || !parser.parse_value() {
        return None;
    }
    parser.skip_ws();
    if parser.pos != bytes.len() {
        return None;
    }

    let mut out = Vec::with_capacity(bytes.len());
    let mut quoted = false;
    let mut escaped = false;
    for &b in bytes {
        if !quoted && is_c_isspace(b) {
            continue;
        }
        out.push(b);
        if quoted && escaped {
            escaped = false;
        } else if quoted && b == b'\\' {
            escaped = true;
        } else if b == b'"' {
            quoted = !quoted;
        }
    }
    String::from_utf8(out).ok()
}

/// Reads a bounded NUL-terminated UTF-16 string without NUL terminator in the returned `Vec<u16>`.
unsafe fn read_bounded_wide(ptr: *const u16, max_len: usize) -> Option<Vec<u16>> {
    if ptr.is_null() {
        return None;
    }
    let mut out = Vec::new();
    for i in 0..=max_len {
        // SAFETY: Caller guarantees `ptr` points to a valid NUL-terminated wide string when within `max_len`.
        let unit = unsafe { *ptr.add(i) };
        if unit == 0 {
            return Some(out);
        }
        if i == max_len {
            return None;
        }
        out.push(unit);
    }
    None
}

fn is_valid_helper_path(helper: &[u16]) -> bool {
    if helper.len() <= 3 || helper.contains(&(b'"' as u16)) {
        return false;
    }
    let is_drive_abs = helper[1] == (b':' as u16) && helper[2] == (b'\\' as u16);
    let is_unc = helper[0] == (b'\\' as u16) && helper[1] == (b'\\' as u16);
    is_drive_abs || is_unc
}

fn is_valid_pipe_name(name: &[u16]) -> bool {
    if name.is_empty() || name.len() > MAX_PIPE_NAME_UTF16_LEN {
        return false;
    }
    name.iter()
        .all(|&ch| matches!(ch, 0x30..=0x39 | 0x41..=0x5A | 0x61..=0x7A) || ch == (b'-' as u16))
}

fn is_valid_method(method: &[u8]) -> bool {
    !method.is_empty()
        && method.len() <= MAX_METHOD_BYTES
        && method.iter().all(|&b| b.is_ascii_lowercase() || b == b'_')
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Valid owned Win32 HANDLE closed exactly once on drop.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

fn launch_daemon(client: &agy_client) -> bool {
    let helper_str = String::from_utf16_lossy(&client.helper);
    let pipe_str = String::from_utf16_lossy(&client.pipe_name);
    let mut cmd: Vec<u16> = format!("\"{helper_str}\" --daemon --pipe {pipe_str}")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let app: Vec<u16> = client
        .helper
        .iter()
        .copied()
        .chain(std::iter::once(0))
        .collect();

    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESHOWWINDOW,
        wShowWindow: SW_HIDE.0 as u16,
        ..Default::default()
    };
    let mut proc_info = PROCESS_INFORMATION::default();

    // SAFETY: `app` and `cmd` are NUL-terminated UTF-16 buffers outliving `CreateProcessW`; handles closed immediately on success.
    let res = unsafe {
        CreateProcessW(
            PCWSTR(app.as_ptr()),
            PWSTR(cmd.as_mut_ptr()),
            None,
            None,
            false,
            CREATE_NO_WINDOW,
            None,
            PCWSTR::null(),
            &startup,
            &mut proc_info,
        )
    };
    if res.is_ok() {
        // SAFETY: `CreateProcessW` succeeded and returned owned thread/process handles.
        unsafe {
            let _ = CloseHandle(proc_info.hThread);
            let _ = CloseHandle(proc_info.hProcess);
        }
        true
    } else {
        false
    }
}

fn query_process_user_sid_bytes(process: HANDLE) -> Option<Vec<u8>> {
    let mut token = HANDLE::default();
    // SAFETY: Queries `TOKEN_QUERY` handle for a valid process handle.
    unsafe {
        OpenProcessToken(process, TOKEN_QUERY, &mut token).ok()?;
    }
    let _token_guard = OwnedHandle(token);

    let mut needed = 0u32;
    // SAFETY: Probe call with null buffer obtains required `TOKEN_USER` byte size.
    unsafe {
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
    }
    if needed == 0 {
        return None;
    }
    let mut buf = vec![0u8; needed as usize];
    // SAFETY: `buf` is allocated to `needed` bytes and aligned for `GetTokenInformation` write.
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
        .ok()?;
    }
    Some(buf)
}

fn verify_same_user_server(pipe: HANDLE) -> bool {
    let mut server_pid = 0u32;
    // SAFETY: Queries PID of the connected Named Pipe server endpoint.
    if unsafe { GetNamedPipeServerProcessId(pipe, &mut server_pid) }.is_err() {
        return false;
    }
    // SAFETY: Opens server process with limited query access to inspect its token SID.
    let Ok(server_proc) =
        (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, server_pid) })
    else {
        return false;
    };
    let _proc_guard = OwnedHandle(server_proc);

    // SAFETY: `GetCurrentProcess()` returns the pseudo-handle for the current process.
    let current_proc = unsafe { GetCurrentProcess() };
    let Some(caller_buf) = query_process_user_sid_bytes(current_proc) else {
        return false;
    };
    let Some(server_buf) = query_process_user_sid_bytes(server_proc) else {
        return false;
    };

    // SAFETY: Both buffers were populated by `GetTokenInformation(..., TokenUser, ...)` and remain alive through `EqualSid`.
    unsafe {
        let caller_tu = &*(caller_buf.as_ptr() as *const TOKEN_USER);
        let server_tu = &*(server_buf.as_ptr() as *const TOKEN_USER);
        EqualSid(caller_tu.User.Sid, server_tu.User.Sid).is_ok()
    }
}

fn overlapped_transfer(
    pipe: HANDLE,
    buffer: &mut [u8],
    writing: bool,
    deadline: Instant,
) -> Option<usize> {
    // SAFETY: Creates an unnamed manual-reset event for single overlapped I/O operation.
    let Ok(event) = (unsafe { CreateEventW(None, true, false, PCWSTR::null()) }) else {
        return None;
    };
    let _event_guard = OwnedHandle(event);

    let mut overlapped = OVERLAPPED {
        hEvent: event,
        ..Default::default()
    };
    let mut transferred = 0u32;

    // SAFETY: `buffer` and `overlapped` stay pinned on this stack frame until completion or `CancelIoEx` + `GetOverlappedResult(..., true)`.
    let io_res = unsafe {
        if writing {
            WriteFile(
                pipe,
                Some(buffer),
                Some(&mut transferred),
                Some(&mut overlapped),
            )
        } else {
            ReadFile(
                pipe,
                Some(buffer),
                Some(&mut transferred),
                Some(&mut overlapped),
            )
        }
    };

    if let Err(err) = io_res {
        // SAFETY: `GetLastError` checks pending async state right after `ReadFile`/`WriteFile`.
        let win_err = unsafe { GetLastError() };
        if win_err != ERROR_IO_PENDING && err.code() != ERROR_IO_PENDING.to_hresult() {
            return None;
        }
        let remaining_ms = deadline
            .checked_duration_since(Instant::now())
            .map(|d| d.as_millis().min(u32::MAX as u128) as u32)
            .unwrap_or(0);
        // SAFETY: Waits on valid event handle.
        let wait = unsafe { WaitForSingleObject(event, remaining_ms) };
        if wait != WAIT_OBJECT_0 {
            // SAFETY: Cancels overlapped operation and waits synchronously before stack variables drop.
            unsafe {
                let _ = CancelIoEx(pipe, Some(&overlapped));
                let _ = GetOverlappedResult(pipe, &overlapped, &mut transferred, true);
            }
            return None;
        }
        // SAFETY: Event signaled; retrieve transferred byte count without waiting.
        if unsafe { GetOverlappedResult(pipe, &overlapped, &mut transferred, false) }.is_err() {
            return None;
        }
    }

    Some(transferred as usize)
}

#[no_mangle]
pub extern "C" fn agy_init(abi_version: c_uint) -> c_int {
    catch_unwind(|| {
        if abi_version != AGY_ABI_VERSION {
            return AGY_INVALID_ARGUMENT;
        }
        INITIALIZED.store(true, Ordering::SeqCst);
        AGY_OK
    })
    .unwrap_or(AGY_INVALID_ARGUMENT)
}

/// Creates a new `agy_client` handle bound to `helper_exe` and `pipe_name`.
///
/// # Safety
/// - `helper_exe` and `pipe_name`, if non-null, must point to valid NUL-terminated UTF-16 wide strings.
/// - `result`, if non-null, must point to writable memory capable of storing one `*mut agy_client`.
#[no_mangle]
pub unsafe extern "C" fn agy_client_create(
    helper_exe: *const u16,
    pipe_name: *const u16,
    result: *mut *mut agy_client,
) -> c_int {
    catch_unwind(|| {
        if !result.is_null() {
            // SAFETY: Caller passed non-null output pointer `result`.
            unsafe {
                *result = ptr::null_mut();
            }
        }
        if !INITIALIZED.load(Ordering::SeqCst)
            || result.is_null()
            || helper_exe.is_null()
            || pipe_name.is_null()
        {
            return AGY_INVALID_ARGUMENT;
        }
        // SAFETY: Validated non-null pointers; reads bounded UTF-16 code units up to explicit cap.
        let Some(helper) = (unsafe { read_bounded_wide(helper_exe, MAX_HELPER_UTF16_LEN) }) else {
            return AGY_INVALID_ARGUMENT;
        };
        // SAFETY: Validated non-null pointer; reads bounded UTF-16 code units up to explicit cap.
        let Some(name) = (unsafe { read_bounded_wide(pipe_name, MAX_PIPE_NAME_UTF16_LEN) }) else {
            return AGY_INVALID_ARGUMENT;
        };

        if !is_valid_helper_path(&helper) || !is_valid_pipe_name(&name) {
            return AGY_INVALID_ARGUMENT;
        }

        let client = Box::new(agy_client {
            helper,
            pipe_name: name,
            lock: Mutex::new(()),
        });
        // SAFETY: `result` was verified non-null above.
        unsafe {
            *result = Box::into_raw(client);
        }
        AGY_OK
    })
    .unwrap_or(AGY_OUT_OF_MEMORY)
}

/// Sends one serialized JSON request over the client's Named Pipe connection.
///
/// # Safety
/// - `client`, if non-null, must be a live handle returned by [`agy_client_create`].
/// - `method` and `params_json`, if non-null, must point to valid NUL-terminated UTF-8 C strings.
/// - `response`, if non-null, must point to writable memory for `*mut c_char` and must be freed via [`agy_free`].
#[no_mangle]
pub unsafe extern "C" fn agy_call(
    client: *mut agy_client,
    method: *const c_char,
    params_json: *const c_char,
    response: *mut *mut c_char,
) -> c_int {
    catch_unwind(|| {
        if !response.is_null() {
            // SAFETY: Caller provided non-null output pointer `response`.
            unsafe {
                *response = ptr::null_mut();
            }
        }
        if client.is_null() || response.is_null() || method.is_null() || params_json.is_null() {
            return AGY_INVALID_ARGUMENT;
        }

        // SAFETY: `method` and `params_json` were checked non-null and are NUL-terminated C strings per C ABI contract.
        let Ok(method_str) = (unsafe { CStr::from_ptr(method) }).to_str() else {
            return AGY_INVALID_ARGUMENT;
        };
        if !is_valid_method(method_str.as_bytes()) {
            return AGY_INVALID_ARGUMENT;
        }

        // SAFETY: `params_json` was checked non-null above.
        let Ok(params_str) = (unsafe { CStr::from_ptr(params_json) }).to_str() else {
            return AGY_INVALID_ARGUMENT;
        };
        let Some(compact) = compact_json_object(params_str) else {
            return AGY_INVALID_ARGUMENT;
        };

        let mut request_bytes =
            format!("{{\"id\":1,\"method\":\"{method_str}\",\"params\":{compact}}}\n").into_bytes();

        // SAFETY: `client` was allocated by `agy_client_create` and is non-null.
        let client_ref = unsafe { &*client };
        let _guard = match client_ref.lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };

        let pipe_path_str = format!(
            r"\\.\pipe\{}",
            String::from_utf16_lossy(&client_ref.pipe_name)
        );
        let pipe_path_wide: Vec<u16> = pipe_path_str
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let connect_deadline = Instant::now() + Duration::from_millis(6000);
        let mut started = false;
        let mut raw_pipe = INVALID_HANDLE_VALUE;

        while Instant::now() < connect_deadline {
            // SAFETY: `pipe_path_wide` is NUL-terminated UTF-16.
            let opened = unsafe {
                CreateFileW(
                    PCWSTR(pipe_path_wide.as_ptr()),
                    GENERIC_READ.0 | GENERIC_WRITE.0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    None,
                )
            };
            match opened {
                Ok(h) if !h.is_invalid() => {
                    raw_pipe = h;
                    break;
                }
                _ => {
                    // SAFETY: Inspects immediate Win32 error from `CreateFileW`.
                    let err = unsafe { GetLastError() };
                    if err == ERROR_PIPE_BUSY {
                        // SAFETY: `pipe_path_wide` is NUL-terminated UTF-16.
                        unsafe {
                            let _ = WaitNamedPipeW(PCWSTR(pipe_path_wide.as_ptr()), 100);
                        }
                    } else if err == ERROR_FILE_NOT_FOUND {
                        if !started {
                            if !launch_daemon(client_ref) {
                                return AGY_CONNECT_FAILED;
                            }
                            started = true;
                        }
                        thread::sleep(Duration::from_millis(40));
                    } else {
                        return AGY_CONNECT_FAILED;
                    }
                }
            }
        }

        if raw_pipe.is_invalid() {
            return AGY_CONNECT_FAILED;
        }
        let pipe_guard = OwnedHandle(raw_pipe);

        if !verify_same_user_server(pipe_guard.0) {
            return AGY_CONNECT_FAILED;
        }

        let io_deadline = Instant::now() + Duration::from_millis(14500);
        let mut sent = 0usize;
        while sent < request_bytes.len() {
            let Some(written) =
                overlapped_transfer(pipe_guard.0, &mut request_bytes[sent..], true, io_deadline)
            else {
                return AGY_IO_UNKNOWN;
            };
            if written == 0 {
                return AGY_IO_UNKNOWN;
            }
            sent += written;
        }

        let mut output: Vec<u8> = Vec::with_capacity(8192);
        let mut chunk = [0u8; 4096];
        loop {
            if output.len() + chunk.len() >= MAX_RESPONSE_CAPACITY {
                return AGY_RESPONSE_TOO_LARGE;
            }
            let Some(received) = overlapped_transfer(pipe_guard.0, &mut chunk, false, io_deadline)
            else {
                return AGY_IO_UNKNOWN;
            };
            if received == 0 {
                return AGY_IO_UNKNOWN;
            }
            if let Some(nl_offset) = chunk[..received].iter().position(|&b| b == b'\n') {
                output.extend_from_slice(&chunk[..nl_offset]);
                if output.last() == Some(&b'\r') {
                    output.pop();
                }
                if output.contains(&0) {
                    return AGY_IO_UNKNOWN;
                }
                let Ok(cstr) = CString::new(output) else {
                    return AGY_OUT_OF_MEMORY;
                };
                // SAFETY: `response` was verified non-null at entry.
                unsafe {
                    *response = cstr.into_raw();
                }
                return AGY_OK;
            }
            output.extend_from_slice(&chunk[..received]);
        }
    })
    .unwrap_or(AGY_IO_UNKNOWN)
}

/// Frees a UTF-8 response buffer previously returned by [`agy_call`].
///
/// # Safety
/// - `response` must either be null or a pointer returned once by [`agy_call`] that has not yet been freed.
#[no_mangle]
pub unsafe extern "C" fn agy_free(response: *mut c_char) {
    let _ = catch_unwind(|| {
        if !response.is_null() {
            // SAFETY: `response` was allocated by `CString::into_raw` in `agy_call` and freed at most once per C ABI contract.
            unsafe {
                drop(CString::from_raw(response));
            }
        }
    });
}

/// Destroys a client handle created by [`agy_client_create`].
///
/// # Safety
/// - `client` must either be null or a live pointer returned by [`agy_client_create`] that is not concurrently used by another thread.
#[no_mangle]
pub unsafe extern "C" fn agy_client_destroy(client: *mut agy_client) {
    let _ = catch_unwind(|| {
        if !client.is_null() {
            // SAFETY: `client` was allocated by `Box::into_raw` in `agy_client_create` and is not concurrently accessed per C ABI contract.
            unsafe {
                drop(Box::from_raw(client));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
        PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    static FFI_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    #[test]
    fn abi_validation_and_json_compactor_match_ground_truth() {
        let _guard = FFI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        INITIALIZED.store(false, Ordering::SeqCst);
        let helper = wide_nul(r"C:\mock\agy-computer-use.exe");
        let pipe = wide_nul("agy-ffi-unit-pipe");
        let mut client: *mut agy_client = ptr::null_mut();

        assert_eq!(agy_init(999), AGY_INVALID_ARGUMENT);
        assert_eq!(
            unsafe { agy_client_create(helper.as_ptr(), pipe.as_ptr(), &mut client) },
            AGY_INVALID_ARGUMENT
        );
        assert!(client.is_null());

        assert_eq!(agy_init(AGY_ABI_VERSION), AGY_OK);

        // Relative helper path or invalid pipe characters must fail
        let rel_helper = wide_nul("agy-computer-use.exe");
        assert_eq!(
            unsafe { agy_client_create(rel_helper.as_ptr(), pipe.as_ptr(), &mut client) },
            AGY_INVALID_ARGUMENT
        );
        let bad_pipe = wide_nul("bad_pipe_underscore");
        assert_eq!(
            unsafe { agy_client_create(helper.as_ptr(), bad_pipe.as_ptr(), &mut client) },
            AGY_INVALID_ARGUMENT
        );

        assert_eq!(
            unsafe { agy_client_create(helper.as_ptr(), pipe.as_ptr(), &mut client) },
            AGY_OK
        );
        assert!(!client.is_null());

        let mut resp: *mut c_char = ptr::null_mut();
        let bad_method = CString::new("bad\"method").unwrap();
        let empty_obj = CString::new("{}").unwrap();
        assert_eq!(
            unsafe { agy_call(client, bad_method.as_ptr(), empty_obj.as_ptr(), &mut resp) },
            AGY_INVALID_ARGUMENT
        );
        assert!(resp.is_null());

        let ok_method = CString::new("system").unwrap();
        let bad_json = CString::new("{invalid-json}").unwrap();
        assert_eq!(
            unsafe { agy_call(client, ok_method.as_ptr(), bad_json.as_ptr(), &mut resp) },
            AGY_INVALID_ARGUMENT
        );
        assert!(resp.is_null());

        // Pretty JSON with Unicode inside strings and C vertical-tab (0x0B) whitespace compacts cleanly
        let pretty = "{\n\x0B  \"operation\": \"set_value\",\n  \"text\": \"C ABI tiếng Việt\"\n}";
        assert_eq!(
            compact_json_object(pretty).as_deref(),
            Some("{\"operation\":\"set_value\",\"text\":\"C ABI tiếng Việt\"}")
        );
        // Non-object JSON rejected
        assert!(compact_json_object("[1, 2, 3]").is_none());
        // Nesting > 40 rejected
        let deep = format!(
            "{}{}",
            "{\"a\":".repeat(41),
            "1".to_string() + &"}".repeat(41)
        );
        assert!(compact_json_object(&deep).is_none());

        unsafe {
            agy_client_destroy(client);
        }
    }

    #[test]
    fn named_pipe_same_user_roundtrip_and_serialization() {
        let _guard = FFI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(agy_init(AGY_ABI_VERSION), AGY_OK);
        let pipe_name_str = format!("agy-ffi-rt-{}", std::process::id());
        let full_pipe = wide_nul(&format!(r"\\.\pipe\{pipe_name_str}"));
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<()>(1);

        let server_thread = thread::spawn(move || {
            let create_instance = || {
                // SAFETY: Creates a local same-process Named Pipe instance (max 4 instances for gap-free handoff).
                let h = unsafe {
                    CreateNamedPipeW(
                        PCWSTR(full_pipe.as_ptr()),
                        PIPE_ACCESS_DUPLEX,
                        PIPE_TYPE_BYTE
                            | PIPE_READMODE_BYTE
                            | PIPE_WAIT
                            | PIPE_REJECT_REMOTE_CLIENTS,
                        4,
                        8192,
                        8192,
                        0,
                        None,
                    )
                };
                assert!(!h.is_invalid());
                OwnedHandle(h)
            };

            let mut current = create_instance();
            let _ = ready_tx.send(());

            for expected_seq in 0..2 {
                unsafe {
                    let _ = ConnectNamedPipe(current.0, None);
                }
                let mut buf = [0u8; 2048];
                let mut read = 0u32;
                unsafe {
                    ReadFile(current.0, Some(&mut buf), Some(&mut read), None).unwrap();
                }
                let req = std::str::from_utf8(&buf[..read as usize]).unwrap();
                assert!(req.contains("\"method\":\"system\""));
                let reply = format!(
                    "{{\"id\":1,\"ok\":true,\"data\":{{\"seq\":{expected_seq},\"platform\":\"windows\"}}}}\n"
                );
                let mut written = 0u32;
                let next = if expected_seq == 0 {
                    Some(create_instance())
                } else {
                    None
                };
                unsafe {
                    WriteFile(current.0, Some(reply.as_bytes()), Some(&mut written), None).unwrap();
                    let _ = DisconnectNamedPipe(current.0);
                }
                if let Some(n) = next {
                    current = n;
                }
            }
        });

        ready_rx.recv().unwrap();

        let helper = wide_nul(r"C:\mock\nonexistent-helper.exe");
        let pipe_w = wide_nul(&pipe_name_str);
        let mut client: *mut agy_client = ptr::null_mut();
        assert_eq!(
            unsafe { agy_client_create(helper.as_ptr(), pipe_w.as_ptr(), &mut client) },
            AGY_OK
        );

        let method = CString::new("system").unwrap();
        let params = CString::new("{ \"operation\": \"status\" }").unwrap();
        for expected_seq in 0..2 {
            let mut resp_ptr: *mut c_char = ptr::null_mut();
            let status =
                unsafe { agy_call(client, method.as_ptr(), params.as_ptr(), &mut resp_ptr) };
            assert_eq!(status, AGY_OK);
            assert!(!resp_ptr.is_null());
            let text = unsafe { CStr::from_ptr(resp_ptr) }
                .to_str()
                .unwrap()
                .to_string();
            unsafe {
                agy_free(resp_ptr);
            }
            assert!(text.contains(&format!("\"seq\":{expected_seq}")));
        }

        unsafe {
            agy_client_destroy(client);
        }
        server_thread.join().unwrap();
    }
}
