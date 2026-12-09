use agy_protocol::VisionHooks;
use agy_win_core::WinCoreService;
use agy_win_vision::VisionEngine;
use serde_json::{json, Map, Value};
use std::env;
use std::io::{self, BufRead, Write};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND,
    ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE,
    HLOCAL, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    EqualSid, GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
    TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FlushFileBuffers, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE,
    OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    GetNamedPipeServerProcessId, WaitNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateProcessW, GetCurrentProcess, OpenProcess, OpenProcessToken,
    WaitForSingleObject, CREATE_NO_WINDOW, DETACHED_PROCESS, PROCESS_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, STARTF_USESHOWWINDOW, STARTUPINFOW,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

const MAX_PIPE_NAME_LEN: usize = 120;
const MAX_REQUEST_LINE_BYTES: usize = 131_072;
const MAX_RESPONSE_LINE_BYTES: usize = 48 * 1024 * 1024;

pub fn is_valid_pipe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_PIPE_NAME_LEN
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Valid owned Win32 HANDLE closed once on drop.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct OwnedLocalSecurityDescriptor(PSECURITY_DESCRIPTOR);

impl Drop for OwnedLocalSecurityDescriptor {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            // SAFETY: Freed with `LocalFree` per `ConvertStringSecurityDescriptorToSecurityDescriptorW` contract.
            unsafe {
                let _ = LocalFree(HLOCAL(self.0 .0));
            }
        }
    }
}

fn query_process_token_user(process: HANDLE) -> Option<Vec<u8>> {
    let mut token = HANDLE::default();
    // SAFETY: Queries `TOKEN_QUERY` handle for a valid process handle.
    unsafe {
        OpenProcessToken(process, TOKEN_QUERY, &mut token).ok()?;
    }
    let _tok_guard = OwnedHandle(token);

    let mut needed = 0u32;
    // SAFETY: Probe call obtains required buffer length for `TokenUser`.
    unsafe {
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
    }
    if needed == 0 {
        return None;
    }
    let mut buf = vec![0u8; needed as usize];
    // SAFETY: `buf` is allocated to `needed` bytes.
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

fn build_current_user_security_descriptor() -> Option<OwnedLocalSecurityDescriptor> {
    // SAFETY: Pseudo-handle for current process.
    let current = unsafe { GetCurrentProcess() };
    let buf = query_process_token_user(current)?;
    // SAFETY: `buf` holds a valid `TOKEN_USER` written by `GetTokenInformation`.
    let sid = unsafe { (*(buf.as_ptr() as *const TOKEN_USER)).User.Sid };

    let mut sid_wstr = PWSTR::null();
    // SAFETY: Converts valid `PSID` into NUL-terminated wide string allocated by `LocalAlloc`.
    unsafe {
        ConvertSidToStringSidW(sid, &mut sid_wstr).ok()?;
    }
    // SAFETY: Reads NUL-terminated SID wide string and frees it immediately via `LocalFree`.
    let sid_string = unsafe {
        let mut len = 0usize;
        while *sid_wstr.0.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(sid_wstr.0, len);
        let text = String::from_utf16_lossy(slice);
        let _ = LocalFree(HLOCAL(sid_wstr.0.cast()));
        text
    };

    // DACL granting GENERIC_ALL exclusively to the current user's SID
    let sddl = format!("D:(A;;GA;;;{sid_string})");
    let sddl_wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: Valid NUL-terminated SDDL string.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_wide.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .ok()?;
    }
    Some(OwnedLocalSecurityDescriptor(sd))
}

fn verify_peer_pid_same_user(peer_pid: u32) -> bool {
    // SAFETY: Opens peer process with limited query access to verify its `TokenUser` SID.
    let Ok(peer_proc) =
        (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, peer_pid) })
    else {
        return false;
    };
    let _peer_guard = OwnedHandle(peer_proc);

    // SAFETY: Pseudo-handle for current process.
    let self_proc = unsafe { GetCurrentProcess() };
    let Some(self_buf) = query_process_token_user(self_proc) else {
        return false;
    };
    let Some(peer_buf) = query_process_token_user(peer_proc) else {
        return false;
    };

    // SAFETY: Both `TOKEN_USER` buffers remain valid through `EqualSid`.
    unsafe {
        let a = &*(self_buf.as_ptr() as *const TOKEN_USER);
        let b = &*(peer_buf.as_ptr() as *const TOKEN_USER);
        EqualSid(a.User.Sid, b.User.Sid).is_ok()
    }
}

fn verify_same_user_pipe_server(pipe: HANDLE) -> bool {
    let mut pid = 0u32;
    // SAFETY: Queries server PID of connected Named Pipe client handle.
    if unsafe { GetNamedPipeServerProcessId(pipe, &mut pid) }.is_err() {
        return false;
    }
    verify_peer_pid_same_user(pid)
}

fn verify_same_user_pipe_client(pipe: HANDLE) -> bool {
    let mut pid = 0u32;
    // SAFETY: Queries client PID of connected Named Pipe server handle.
    if unsafe { GetNamedPipeClientProcessId(pipe, &mut pid) }.is_err() {
        return false;
    }
    verify_peer_pid_same_user(pid)
}

fn overlapped_io(
    pipe: HANDLE,
    buffer: &mut [u8],
    writing: bool,
    deadline: Instant,
) -> Result<usize, ()> {
    // SAFETY: Creates unnamed manual-reset event for single overlapped I/O transfer.
    let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(|_| ())?;
    let _ev_guard = OwnedHandle(event);

    let mut ov = OVERLAPPED {
        hEvent: event,
        ..Default::default()
    };
    let mut done = 0u32;

    // SAFETY: `buffer` and `ov` outlive completion or synchronous `CancelIoEx` + `GetOverlappedResult(..., true)`.
    let res = unsafe {
        if writing {
            WriteFile(pipe, Some(buffer), Some(&mut done), Some(&mut ov))
        } else {
            ReadFile(pipe, Some(buffer), Some(&mut done), Some(&mut ov))
        }
    };

    if let Err(err) = res {
        // SAFETY: Reads immediate thread Win32 error.
        let last = unsafe { GetLastError() };
        if last == ERROR_BROKEN_PIPE {
            return Ok(0);
        }
        if last != ERROR_IO_PENDING && err.code() != ERROR_IO_PENDING.to_hresult() {
            return Err(());
        }
        let rem_ms = deadline
            .checked_duration_since(Instant::now())
            .map(|d| d.as_millis().min(u32::MAX as u128) as u32)
            .unwrap_or(0);
        // SAFETY: Waits on valid event handle.
        let wait = unsafe { WaitForSingleObject(event, rem_ms) };
        if wait != WAIT_OBJECT_0 {
            // SAFETY: Cancels pending overlapped I/O and waits for kernel release before stack frame exits.
            unsafe {
                let _ = CancelIoEx(pipe, Some(&ov));
                let _ = GetOverlappedResult(pipe, &ov, &mut done, true);
            }
            return Err(());
        }
        // SAFETY: Event signaled; retrieve transferred count.
        if unsafe { GetOverlappedResult(pipe, &ov, &mut done, false) }.is_err() {
            return Err(());
        }
    }

    Ok(done as usize)
}

fn write_all_overlapped(pipe: HANDLE, data: &[u8], deadline: Instant) -> bool {
    let mut buf = data.to_vec();
    let mut sent = 0usize;
    while sent < buf.len() {
        let Ok(n) = overlapped_io(pipe, &mut buf[sent..], true, deadline) else {
            return false;
        };
        if n == 0 {
            return false;
        }
        sent += n;
    }
    true
}

fn read_line_overlapped(
    pipe: HANDLE,
    max_bytes: usize,
    deadline: Instant,
) -> Result<Option<String>, &'static str> {
    let mut acc = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        let n = overlapped_io(pipe, &mut chunk, false, deadline).map_err(|_| "IO_ERROR")?;
        if n == 0 {
            if acc.is_empty() {
                return Ok(None);
            }
            let text = String::from_utf8(acc).map_err(|_| "INVALID_UTF8")?;
            return Ok(Some(text));
        }
        if let Some(pos) = chunk[..n].iter().position(|&b| b == b'\n') {
            if acc.len() + pos > max_bytes {
                return Err("TOO_LARGE");
            }
            acc.extend_from_slice(&chunk[..pos]);
            if acc.last() == Some(&b'\r') {
                acc.pop();
            }
            let text = String::from_utf8(acc).map_err(|_| "INVALID_UTF8")?;
            return Ok(Some(text));
        }
        if acc.len() + n > max_bytes {
            return Err("TOO_LARGE");
        }
        acc.extend_from_slice(&chunk[..n]);
    }
}

/// Processes one native JSON-line request against `WinCoreService`, matching `native/Program.cs` `HandleLine` 100%.
pub fn handle_native_line(line: &str, core: &WinCoreService) -> String {
    if line.len() > MAX_REQUEST_LINE_BYTES {
        let reply = json!({
            "ok": false,
            "error": {
                "code": "INVALID_ARGUMENT",
                "message": "Request is too large.",
                "retry": "correct_request"
            }
        });
        return serde_json::to_string(&reply).unwrap_or_default();
    }

    let parsed: Result<Value, _> = serde_json::from_str(line);
    let reply = match parsed {
        Err(_) => json!({
            "ok": false,
            "error": {
                "code": "INVALID_ARGUMENT",
                "message": "Invalid request or unavailable control. Observe again.",
                "delivery": "not_sent",
                "retry": "observe_first"
            }
        }),
        Ok(req) => {
            let id_val = req.get("id").cloned();
            let method_opt = req.get("method").and_then(Value::as_str);
            let params_opt = req.get("params");
            match (id_val.clone(), method_opt, params_opt) {
                (Some(id), Some(m), Some(params)) => match core.dispatch(m, params) {
                    Ok(data) => {
                        let mut out = Map::new();
                        out.insert("id".to_string(), id);
                        out.insert("ok".to_string(), Value::Bool(true));
                        out.insert("data".to_string(), data);
                        Value::Object(out)
                    }
                    Err(err) => {
                        let mut err_obj = Map::new();
                        err_obj.insert("code".to_string(), Value::String(err.code));
                        err_obj.insert("message".to_string(), Value::String(err.message));
                        if let Some(details) = err.details {
                            err_obj.insert("details".to_string(), details);
                        }
                        let retry = if m == "act" {
                            "observe_first"
                        } else {
                            "correct_request"
                        };
                        err_obj.insert("retry".to_string(), Value::String(retry.to_string()));

                        let mut out = Map::new();
                        out.insert("id".to_string(), id);
                        out.insert("ok".to_string(), Value::Bool(false));
                        out.insert("error".to_string(), Value::Object(err_obj));
                        Value::Object(out)
                    }
                },
                _ => {
                    let is_mutating =
                        matches!(method_opt, Some("act" | "system" | "batch" | "read"));
                    let delivery = if is_mutating { "unknown" } else { "not_sent" };
                    let mut out = Map::new();
                    if let Some(id) = id_val {
                        out.insert("id".to_string(), id);
                    }
                    out.insert("ok".to_string(), Value::Bool(false));
                    out.insert(
                        "error".to_string(),
                        json!({
                            "code": "INVALID_ARGUMENT",
                            "message": "Invalid request or unavailable control. Observe again.",
                            "delivery": delivery,
                            "retry": "observe_first"
                        }),
                    );
                    Value::Object(out)
                }
            }
        }
    };

    serde_json::to_string(&reply).unwrap_or_else(|_| {
        r#"{"ok":false,"error":{"code":"DESKTOP_ERROR","message":"Serialization failed."}}"#
            .to_string()
    })
}

/// Runs the Named Pipe server daemon (`--daemon --pipe <name> [--idle-seconds <15..900>] [--control-paused]`),
/// matching `native/Program.Pipe.cs` `RunPipe` 100%.
pub fn run_pipe_daemon(args: &[String]) -> i32 {
    let Some(pipe_idx) = args.iter().position(|a| a == "--pipe") else {
        return 1;
    };
    let Some(pipe_name) = args.get(pipe_idx + 1) else {
        return 1;
    };
    if !is_valid_pipe_name(pipe_name) {
        return 1;
    }

    let idle_secs: u64 = args
        .iter()
        .position(|a| a == "--idle-seconds")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse::<u64>().ok())
        .map(|s| s.clamp(15, 900))
        .unwrap_or(300);

    let control_paused = args.iter().any(|a| a == "--control-paused");
    let vision = Arc::new(if control_paused {
        VisionEngine::with_preserved_stop()
    } else {
        VisionEngine::new()
    });
    let hooks: Arc<dyn VisionHooks> = vision.clone();
    let Ok(core) = WinCoreService::new(hooks) else {
        return 1;
    };

    let sd_holder = build_current_user_security_descriptor();
    let full_pipe_wide: Vec<u16> = format!(r"\\.\pipe\{pipe_name}")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let create_pipe_instance = |first: bool| -> Option<OwnedHandle> {
        let mut sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd_holder
                .as_ref()
                .map(|s| s.0 .0)
                .unwrap_or(ptr::null_mut()),
            bInheritHandle: false.into(),
        };
        let sa_ptr = if sd_holder.is_some() {
            Some(&sa as *const SECURITY_ATTRIBUTES)
        } else {
            let _ = &mut sa;
            None
        };
        let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first {
            open_mode |= windows::Win32::Storage::FileSystem::FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        // SAFETY: Creates current-user-DACL, remote-rejecting overlapped Named Pipe (max 16 instances for gap-free rotation).
        let pipe = unsafe {
            CreateNamedPipeW(
                PCWSTR(full_pipe_wide.as_ptr()),
                open_mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                16,
                65536,
                65536,
                0,
                sa_ptr,
            )
        };
        if pipe.is_invalid() {
            None
        } else {
            Some(OwnedHandle(pipe))
        }
    };

    let Some(mut pipe_guard) = create_pipe_instance(true) else {
        drop(core);
        vision.shutdown();
        return 1;
    };

    loop {
        // Overlapped ConnectNamedPipe with idle timeout
        // SAFETY: Creates manual-reset event for overlapped connect wait.
        let Ok(connect_ev) = (unsafe { CreateEventW(None, true, false, PCWSTR::null()) }) else {
            break;
        };
        let _ev_guard = OwnedHandle(connect_ev);
        let mut ov = OVERLAPPED {
            hEvent: connect_ev,
            ..Default::default()
        };

        // SAFETY: `ov` stays alive on this stack frame until connect completes or `CancelIoEx` + `GetOverlappedResult(..., true)`.
        let conn_res = unsafe { ConnectNamedPipe(pipe_guard.0, Some(&mut ov)) };
        if let Err(err) = conn_res {
            // SAFETY: Reads immediate Win32 error after `ConnectNamedPipe`.
            let code = unsafe { GetLastError() };
            if code == ERROR_PIPE_CONNECTED || err.code() == ERROR_PIPE_CONNECTED.to_hresult() {
                // Client connected between CreateNamedPipeW and ConnectNamedPipe
            } else if code == ERROR_IO_PENDING || err.code() == ERROR_IO_PENDING.to_hresult() {
                let wait_ms = (idle_secs * 1000).min(u32::MAX as u64) as u32;
                // SAFETY: Waits up to `idle_secs` for a client connection.
                let wait = unsafe { WaitForSingleObject(connect_ev, wait_ms) };
                if wait != WAIT_OBJECT_0 {
                    let mut dummy = 0u32;
                    // SAFETY: Cancels pending connect and waits synchronously before dropping `ov`.
                    unsafe {
                        let _ = CancelIoEx(pipe_guard.0, Some(&ov));
                        let _ = GetOverlappedResult(pipe_guard.0, &ov, &mut dummy, true);
                    }
                    // Idle timeout expired: exit cleanly and release executable!
                    break;
                }
            } else {
                match create_pipe_instance(false) {
                    Some(next) => {
                        pipe_guard = next;
                        continue;
                    }
                    None => break,
                }
            }
        }

        if !verify_same_user_pipe_client(pipe_guard.0) {
            let next_opt = create_pipe_instance(false);
            // SAFETY: Disconnects unauthorized peer before rotating handle.
            unsafe {
                let _ = DisconnectNamedPipe(pipe_guard.0);
            }
            match next_opt {
                Some(next) => {
                    pipe_guard = next;
                    continue;
                }
                None => break,
            }
        }

        let read_deadline = Instant::now() + Duration::from_secs(5);
        match read_line_overlapped(pipe_guard.0, MAX_REQUEST_LINE_BYTES, read_deadline) {
            Ok(None) => {}
            Err("TOO_LARGE") => {
                let err_line = r#"{"ok":false,"error":{"code":"INVALID_ARGUMENT","message":"Request exceeds maximum line size."}}"#.to_string() + "\n";
                let _ = write_all_overlapped(
                    pipe_guard.0,
                    err_line.as_bytes(),
                    Instant::now() + Duration::from_secs(5),
                );
            }
            Err(_) => {}
            Ok(Some(line)) => {
                let parsed: Result<Value, _> = serde_json::from_str(&line);
                match parsed {
                    Err(_) => {
                        let err_line = r#"{"ok":false,"error":{"code":"INVALID_ARGUMENT","message":"Invalid JSON request."}}"#.to_string() + "\n";
                        let _ = write_all_overlapped(
                            pipe_guard.0,
                            err_line.as_bytes(),
                            Instant::now() + Duration::from_secs(5),
                        );
                    }
                    Ok(v) if !v.is_object() => {
                        let err_line = r#"{"ok":false,"error":{"code":"INVALID_ARGUMENT","message":"Request must be a JSON object."}}"#.to_string() + "\n";
                        let _ = write_all_overlapped(
                            pipe_guard.0,
                            err_line.as_bytes(),
                            Instant::now() + Duration::from_secs(5),
                        );
                    }
                    Ok(v) => {
                        if v.get("method").and_then(Value::as_str) == Some("shutdown") {
                            let mut out = Map::new();
                            if let Some(req_id) = v.get("id") {
                                out.insert("id".to_string(), req_id.clone());
                            }
                            out.insert("ok".to_string(), Value::Bool(true));
                            out.insert("data".to_string(), json!({ "stopped": true }));
                            let mut reply = serde_json::to_string(&Value::Object(out))
                                .unwrap_or_else(|_| {
                                    r#"{"ok":true,"data":{"stopped":true}}"#.to_string()
                                });
                            reply.push('\n');
                            let _ = write_all_overlapped(
                                pipe_guard.0,
                                reply.as_bytes(),
                                Instant::now() + Duration::from_secs(5),
                            );
                            // SAFETY: Flushes response bytes before daemon process exits.
                            unsafe {
                                let _ = FlushFileBuffers(pipe_guard.0);
                                let _ = DisconnectNamedPipe(pipe_guard.0);
                            }
                            break;
                        }

                        // 13-second request watchdog matching `Program.Pipe.cs`
                        let done_flag = Arc::new(AtomicBool::new(false));
                        let wd_done = Arc::clone(&done_flag);
                        thread::spawn(move || {
                            let deadline = Instant::now() + Duration::from_secs(13);
                            while Instant::now() < deadline {
                                if wd_done.load(Ordering::Acquire) {
                                    return;
                                }
                                thread::sleep(Duration::from_millis(100));
                            }
                            if !wd_done.load(Ordering::Acquire) {
                                agy_win_core::native::release_owned_input();
                                std::process::exit(124);
                            }
                        });

                        let mut reply = handle_native_line(&line, &core);
                        done_flag.store(true, Ordering::Release);
                        reply.push('\n');
                        let _ = write_all_overlapped(
                            pipe_guard.0,
                            reply.as_bytes(),
                            Instant::now() + Duration::from_secs(10),
                        );
                    }
                }
            }
        }

        let next_pipe_guard = create_pipe_instance(false);
        // SAFETY: Flushes and disconnects pipe handle at end of single-request turn, while `next_pipe_guard` keeps pipe namespace alive.
        unsafe {
            let _ = FlushFileBuffers(pipe_guard.0);
            let _ = DisconnectNamedPipe(pipe_guard.0);
        }
        match next_pipe_guard {
            Some(next) => pipe_guard = next,
            None => break,
        }
    }

    drop(core);
    vision.shutdown();
    0
}

/// Sends a single JSON-line request over `\\.\pipe\<pipe_name>` (verifying same-user server SID).
fn send_pipe_line_once(pipe_name: &str, request_line: &str, connect_wait_ms: u64) -> Value {
    if !is_valid_pipe_name(pipe_name) || request_line.len() > MAX_REQUEST_LINE_BYTES {
        return json!({
            "id": 1,
            "ok": false,
            "error": {
                "code": "INVALID_ARGUMENT",
                "message": "Invalid pipe name or oversized request.",
                "delivery": "not_sent"
            }
        });
    }

    let full_pipe_wide: Vec<u16> = format!(r"\\.\pipe\{pipe_name}")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let connect_deadline = Instant::now() + Duration::from_millis(connect_wait_ms);
    let mut raw_pipe = INVALID_HANDLE_VALUE;
    let mut access_denied = false;

    loop {
        // SAFETY: `full_pipe_wide` is NUL-terminated UTF-16.
        let opened = unsafe {
            CreateFileW(
                PCWSTR(full_pipe_wide.as_ptr()),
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
                // SAFETY: Inspects Win32 error code immediately after `CreateFileW`.
                let err = unsafe { GetLastError() };
                if err.0 == 5 {
                    // ERROR_ACCESS_DENIED
                    access_denied = true;
                    break;
                }
                if err == ERROR_PIPE_BUSY && Instant::now() < connect_deadline {
                    // SAFETY: Waits briefly for busy pipe instance.
                    unsafe {
                        let _ = WaitNamedPipeW(PCWSTR(full_pipe_wide.as_ptr()), 80);
                    }
                    continue;
                }
                if err == ERROR_FILE_NOT_FOUND && Instant::now() < connect_deadline {
                    thread::sleep(Duration::from_millis(25));
                    continue;
                }
                break;
            }
        }
    }

    if raw_pipe.is_invalid() {
        let code = if access_denied {
            "PIPE_ACCESS_DENIED"
        } else {
            "PIPE_NOT_READY"
        };
        return json!({
            "id": 1,
            "ok": false,
            "error": {
                "code": code,
                "message": "A same-user desktop daemon connection was not established.",
                "delivery": "not_sent"
            }
        });
    }
    let pipe_guard = OwnedHandle(raw_pipe);

    if !verify_same_user_pipe_server(pipe_guard.0) {
        return json!({
            "id": 1,
            "ok": false,
            "error": {
                "code": "PIPE_ACCESS_DENIED",
                "message": "A same-user desktop daemon connection was not established.",
                "delivery": "not_sent"
            }
        });
    }

    let io_deadline = Instant::now() + Duration::from_millis(14_000);
    let mut payload = request_line.trim_end_matches(&['\r', '\n'][..]).to_string();
    payload.push('\n');

    if !write_all_overlapped(pipe_guard.0, payload.as_bytes(), io_deadline) {
        return json!({
            "id": 1,
            "ok": false,
            "error": {
                "code": "PIPE_IO_UNKNOWN",
                "message": "Connection interrupted; action delivery is unknown. Inspect current state.",
                "delivery": "unknown"
            }
        });
    }

    match read_line_overlapped(pipe_guard.0, MAX_RESPONSE_LINE_BYTES, io_deadline) {
        Ok(Some(reply_str)) => serde_json::from_str(&reply_str).unwrap_or_else(|_| {
            json!({
                "id": 1,
                "ok": false,
                "error": {
                    "code": "PIPE_IO_UNKNOWN",
                    "message": "Connection interrupted; action delivery is unknown. Inspect current state.",
                    "delivery": "unknown"
                }
            })
        }),
        _ => json!({
            "id": 1,
            "ok": false,
            "error": {
                "code": "PIPE_IO_UNKNOWN",
                "message": "Connection interrupted; action delivery is unknown. Inspect current state.",
                "delivery": "unknown"
            }
        }),
    }
}

/// Entrypoint for `--pipe-client <name>`, matching `Program.Pipe.cs` `RunPipeClient` 100%.
pub fn run_pipe_client_stdio(pipe_name: &str) -> i32 {
    let stdin = io::stdin();
    let mut line = String::new();
    if stdin.lock().read_line(&mut line).is_err() || line.trim().is_empty() {
        let err = json!({
            "id": 1,
            "ok": false,
            "error": {
                "code": "PIPE_IO_UNKNOWN",
                "message": "A same-user desktop daemon connection was not established.",
                "delivery": "not_sent"
            }
        });
        println!("{}", serde_json::to_string(&err).unwrap_or_default());
        return 0;
    }
    let reply = send_pipe_line_once(pipe_name, &line, 500);
    println!("{}", serde_json::to_string(&reply).unwrap_or_default());
    0
}

/// Sends a method/params request to the Named Pipe daemon, auto-spawning `--daemon --pipe <name>`
/// detached if `auto_start` is true (`src/ipc-client.mjs` `pipeRequest` parity).
pub fn pipe_request(method: &str, params: &Value, pipe_name: &str, auto_start: bool) -> Value {
    let req_line = serde_json::to_string(&json!({
        "id": 1,
        "method": method,
        "params": params
    }))
    .unwrap_or_else(|_| {
        r#"{"id":1,"method":"system","params":{"operation":"status"}}"#.to_string()
    });

    let mut started = false;
    let deadline = Instant::now() + Duration::from_millis(6000);

    loop {
        let reply = send_pipe_line_once(pipe_name, &req_line, 120);
        let not_ready = reply
            .get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_str)
            == Some("PIPE_NOT_READY");

        if !not_ready || !auto_start || Instant::now() >= deadline {
            return reply;
        }

        if !started {
            if let Ok(exe) = env::current_exe() {
                let exe_str = exe.to_string_lossy();
                let app_wide: Vec<u16> = exe_str.encode_utf16().chain(std::iter::once(0)).collect();
                let mut cmd_wide: Vec<u16> = format!("\"{exe_str}\" --daemon --pipe {pipe_name}")
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect();
                let startup = STARTUPINFOW {
                    cb: std::mem::size_of::<STARTUPINFOW>() as u32,
                    dwFlags: STARTF_USESHOWWINDOW,
                    wShowWindow: SW_HIDE.0 as u16,
                    ..Default::default()
                };
                let mut proc_info = PROCESS_INFORMATION::default();
                // SAFETY: `bInheritHandles = false` guarantees the background daemon never inherits
                // the short-lived CLI parent's stdout/stderr pipes (`Command::output` / `execFileSync`).
                let ok = unsafe {
                    CreateProcessW(
                        PCWSTR(app_wide.as_ptr()),
                        PWSTR(cmd_wide.as_mut_ptr()),
                        None,
                        None,
                        false,
                        CREATE_NO_WINDOW | DETACHED_PROCESS,
                        None,
                        PCWSTR::null(),
                        &startup,
                        &mut proc_info,
                    )
                };
                if ok.is_ok() {
                    // SAFETY: Closes returned process and thread handles immediately after detached launch.
                    unsafe {
                        let _ = CloseHandle(proc_info.hThread);
                        let _ = CloseHandle(proc_info.hProcess);
                    }
                }
            }
            started = true;
        }
        thread::sleep(Duration::from_millis(60));
    }
}

/// Entrypoint for `--native-stdio` (raw native JSON-line helper stdio matching `native/Program.cs`).
pub fn run_native_stdio_helper(control_paused: bool) -> i32 {
    let vision = Arc::new(if control_paused {
        VisionEngine::with_preserved_stop()
    } else {
        VisionEngine::new()
    });
    vision.on_control_stopped(|_reason| {
        let mut out = io::stdout().lock();
        let _ = writeln!(out, r#"{{"event":"control_stopped"}}"#);
        let _ = out.flush();
    });

    let hooks: Arc<dyn VisionHooks> = vision.clone();
    let Ok(core) = WinCoreService::new(hooks) else {
        return 1;
    };

    let stdin = io::stdin();
    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let reply = handle_native_line(&line, &core);
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{reply}");
        let _ = out.flush();
    }

    drop(core);
    vision.shutdown();
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use agy_protocol::NoopVisionHooks;

    #[test]
    fn malformed_mutating_request_reports_unknown_delivery_while_read_reports_not_sent() {
        let core = WinCoreService::new(Arc::new(NoopVisionHooks::new())).unwrap();
        let mut_line = handle_native_line(r#"{"id":7,"method":"act"}"#, &core);
        let mut_val: Value = serde_json::from_str(&mut_line).unwrap();
        assert_eq!(mut_val["ok"], false);
        assert_eq!(mut_val["error"]["delivery"], "unknown");

        let ro_line = handle_native_line(r#"{"id":8,"method":"windows"}"#, &core);
        let ro_val: Value = serde_json::from_str(&ro_line).unwrap();
        assert_eq!(ro_val["ok"], false);
        assert_eq!(ro_val["error"]["delivery"], "not_sent");
    }
}
