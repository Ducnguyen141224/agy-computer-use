#![cfg_attr(not(test), windows_subsystem = "windows")]
//! 1-click Pure-Rust Win32 GUI Installer & Updater (`AGY-Computer-Use-Setup-x64.exe`).
//! Supports self-contained embedded payload (`AGYSETUPV1` trailer) for instant <0.5s offline install,
//! automatic WinHTTP GitHub Releases fallback, silent CLI mode (`--silent`), and live locked-binary hot-swap.

use flate2::read::DeflateDecoder;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::env;
use std::ffi::c_void;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;
use windows::Win32::Foundation::{
    COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
    InvalidateRect, SelectObject, SetBkMode, SetTextColor, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY,
    DEFAULT_CHARSET, DEFAULT_PITCH, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK,
    FF_DONTCARE, FW_BOLD, FW_NORMAL, FW_SEMIBOLD, HBRUSH, HDC, HFONT, HGDIOBJ, OUT_TT_PRECIS,
    PAINTSTRUCT, TRANSPARENT,
};
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
    KEY_READ, KEY_WRITE, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::UI::HiDpi::{
    GetDpiForSystem, GetDpiForWindow, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    GetSystemMetrics, LoadCursorW, MessageBoxW, PostMessageW, PostQuitMessage,
    RegisterClassExW, SendMessageTimeoutW, SendMessageW, SetWindowTextW, ShowWindow,
    TranslateMessage, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, HMENU, HWND_BROADCAST,
    IDC_ARROW, MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MSG, SMTO_ABORTIFHUNG, SM_CXSCREEN,
    SM_CYSCREEN, SW_SHOW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_COMMAND, WM_CREATE,
    WM_CTLCOLORBTN, WM_CTLCOLORSTATIC, WM_DESTROY, WM_PAINT, WM_SETFONT, WM_SETTINGCHANGE,
    WNDCLASSEXW, WS_CAPTION, WS_CHILD, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP,
    WS_VISIBLE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows_core::{w, PCWSTR};

pub const TRAILER_MAGIC: &[u8; 10] = b"AGYSETUPV1";
pub const TRAILER_SIZE: u64 = 8 + 32 + 10; // u64 zip_len + 32-byte sha256 + 10-byte magic
const DEFAULT_RELEASE_API_URL: &str =
    "https://api.github.com/repos/Ducnguyen141224/agy-computer-use/releases/latest";
const RELEASE_ZIP_ASSET_NAME: &str = "agy-computer-use-windows-x64.zip";
const RELEASE_SHA256_ASSET_NAME: &str = "agy-computer-use-windows-x64.zip.sha256";

const ID_BTN_INSTALL: usize = 1001;
const ID_BTN_EXTENSION: usize = 1002;
const ID_CHK_AUTO_UPDATE: usize = 1003;
const ID_CHK_ADD_PATH: usize = 1004;

const WM_INSTALL_PROGRESS: u32 = WM_APP + 20;
const WM_INSTALL_FINISHED: u32 = WM_APP + 21;

const BM_GETCHECK_MSG: u32 = 0x00F0;
const BM_SETCHECK_MSG: u32 = 0x00F1;
const BST_CHECKED_VAL: usize = 1;
const CF_UNICODETEXT_VAL: u32 = 13;

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn to_wide_buf(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn default_install_dir() -> PathBuf {
    if let Ok(custom) = env::var("AGY_INSTALL_DIR") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    if let Ok(local) = env::var("LOCALAPPDATA") {
        if !local.trim().is_empty() {
            return PathBuf::from(local).join("agy-computer-use");
        }
    }
    if let Ok(profile) = env::var("USERPROFILE") {
        if !profile.trim().is_empty() {
            return PathBuf::from(profile)
                .join("AppData")
                .join("Local")
                .join("agy-computer-use");
        }
    }
    env::temp_dir().join("agy-computer-use")
}

fn detect_existing_version(install_dir: &Path) -> Option<String> {
    let exe = install_dir.join("bin").join("agy-computer-use.exe");
    if !exe.is_file() {
        return None;
    }
    let out = Command::new(&exe).arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.split_whitespace()
        .nth(1)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    let d = h.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&d);
    out
}

pub fn sha256_hex(data: &[u8]) -> String {
    let raw = sha256_bytes(data);
    let mut s = String::with_capacity(64);
    for b in raw {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Inspects an installer executable for an appended `[ZIP][u64 len][32B sha256]["AGYSETUPV1"]` payload.
pub fn read_embedded_payload_from_file(exe_path: &Path) -> Result<Option<Vec<u8>>, String> {
    let mut file =
        File::open(exe_path).map_err(|e| format!("Không thể mở tệp bộ cài '{}': {e}", exe_path.display()))?;
    let total_len = file
        .metadata()
        .map_err(|e| format!("Không thể đọc kích thước bộ cài: {e}"))?
        .len();
    if total_len < TRAILER_SIZE {
        return Ok(None);
    }

    file.seek(SeekFrom::End(-(TRAILER_SIZE as i64)))
        .map_err(|e| format!("Lỗi đọc trailer bộ cài: {e}"))?;
    let mut trailer = [0u8; TRAILER_SIZE as usize];
    file.read_exact(&mut trailer)
        .map_err(|e| format!("Lỗi đọc dữ liệu trailer: {e}"))?;

    if &trailer[40..50] != TRAILER_MAGIC {
        return Ok(None);
    }

    let zip_len = u64::from_le_bytes([
        trailer[0], trailer[1], trailer[2], trailer[3], trailer[4], trailer[5], trailer[6],
        trailer[7],
    ]);
    let mut expected_sha = [0u8; 32];
    expected_sha.copy_from_slice(&trailer[8..40]);

    let payload_end = total_len - TRAILER_SIZE;
    if zip_len == 0 || zip_len > payload_end || zip_len > 220 * 1024 * 1024 {
        return Err("Dữ liệu nhúng trong bộ cài bị hỏng (kích thước không hợp lệ).".to_string());
    }

    let payload_start = payload_end - zip_len;
    file.seek(SeekFrom::Start(payload_start))
        .map_err(|e| format!("Không thể định vị gói dữ liệu nhúng: {e}"))?;
    let mut zip_bytes = vec![0u8; zip_len as usize];
    file.read_exact(&mut zip_bytes)
        .map_err(|e| format!("Không thể đọc gói dữ liệu nhúng: {e}"))?;

    let actual_sha = sha256_bytes(&zip_bytes);
    if actual_sha != expected_sha {
        return Err("Kiểm tra toàn vẹn SHA-256 của bộ cài thất bại! Vui lòng tải lại tệp Setup.exe.".to_string());
    }
    Ok(Some(zip_bytes))
}

struct WinHttpHandle(*mut c_void);
impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn winhttp_get_bytes(raw_url: &str, timeout_ms: i32, max_bytes: usize) -> Result<Vec<u8>, String> {
    let parsed = Url::parse(raw_url).map_err(|e| format!("URL không hợp lệ '{raw_url}': {e}"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| format!("Thiếu tên miền trong URL '{raw_url}'"))?;
    let is_loopback = matches!(host, "127.0.0.1" | "localhost");
    let is_https = match parsed.scheme() {
        "https" => true,
        "http" if is_loopback => false,
        other => return Err(format!("Giao thức không được phép '{other}'")),
    };
    let port = parsed
        .port_or_known_default()
        .unwrap_or(if is_https { 443 } else { 80 });
    let mut pq = parsed.path().to_string();
    if pq.is_empty() {
        pq.push('/');
    }
    if let Some(q) = parsed.query() {
        pq.push('?');
        pq.push_str(q);
    }

    let ua_w = to_wide_null(&format!("agy-computer-use-setup/{}", env!("CARGO_PKG_VERSION")));
    let host_w = to_wide_null(host);
    let verb_w = to_wide_null("GET");
    let path_w = to_wide_null(&pq);
    let headers_utf16: Vec<u16> =
        "Accept: application/vnd.github+json, application/octet-stream, */*\r\nX-GitHub-Api-Version: 2022-11-28\r\n"
            .encode_utf16()
            .collect();

    unsafe {
        let s_raw = WinHttpOpen(
            PCWSTR(ua_w.as_ptr()),
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if s_raw.is_null() {
            return Err("Không thể khởi tạo kết nối WinHTTP.".to_string());
        }
        let session = WinHttpHandle(s_raw);
        let t = timeout_ms.max(2000);
        let _ = WinHttpSetTimeouts(session.0, t, t, t, t);

        let c_raw = WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), port, 0);
        if c_raw.is_null() {
            return Err(format!("Không thể kết nối tới {host}:{port}."));
        }
        let connect = WinHttpHandle(c_raw);
        let flags = if is_https {
            WINHTTP_FLAG_SECURE
        } else {
            WINHTTP_OPEN_REQUEST_FLAGS(0)
        };
        let r_raw = WinHttpOpenRequest(
            connect.0,
            PCWSTR(verb_w.as_ptr()),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        );
        if r_raw.is_null() {
            return Err("Không thể mở yêu cầu tải xuống.".to_string());
        }
        let req = WinHttpHandle(r_raw);

        WinHttpSendRequest(req.0, Some(&headers_utf16), None, 0, 0, 0)
            .map_err(|e| format!("Lỗi mạng khi kết nối {host}: {e}"))?;
        WinHttpReceiveResponse(req.0, std::ptr::null_mut())
            .map_err(|e| format!("Không nhận được phản hồi từ {host}: {e}"))?;

        let mut status_code: u32 = 0;
        let mut status_len = size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status_code as *mut u32).cast::<c_void>()),
            &mut status_len,
            std::ptr::null_mut(),
        )
        .map_err(|e| format!("Lỗi đọc mã trạng thái HTTP: {e}"))?;

        let mut out = Vec::new();
        loop {
            let mut avail: u32 = 0;
            WinHttpQueryDataAvailable(req.0, &mut avail)
                .map_err(|e| format!("Lỗi đọc luồng dữ liệu: {e}"))?;
            if avail == 0 {
                break;
            }
            let chunk = (avail as usize).min(64 * 1024);
            if out.len().saturating_add(chunk) > max_bytes {
                return Err("Tệp tải về vượt quá giới hạn an toàn.".to_string());
            }
            let start = out.len();
            out.resize(start + chunk, 0);
            let mut read_now: u32 = 0;
            WinHttpReadData(
                req.0,
                out[start..].as_mut_ptr().cast::<c_void>(),
                chunk as u32,
                &mut read_now,
            )
            .map_err(|e| format!("Lỗi nhận dữ liệu tải về: {e}"))?;
            out.truncate(start + read_now as usize);
            if read_now == 0 {
                break;
            }
        }
        if !(200..300).contains(&status_code) {
            return Err(format!("Máy chủ GitHub trả về mã lỗi HTTP {status_code}."));
        }
        Ok(out)
    }
}

fn download_latest_release_zip(api_url: &str) -> Result<Vec<u8>, String> {
    let raw = winhttp_get_bytes(api_url, 20_000, 2 * 1024 * 1024)?;
    let val: Value = serde_json::from_slice(&raw)
        .map_err(|e| format!("Dữ liệu phát hành GitHub không hợp lệ: {e}"))?;
    let assets = val
        .get("assets")
        .and_then(Value::as_array)
        .ok_or_else(|| "Bản phát hành trên GitHub chưa có tệp đính kèm.".to_string())?;

    let mut zip_url = None;
    let mut sha_url = None;
    for a in assets {
        let name = a.get("name").and_then(Value::as_str).unwrap_or("");
        let dl = a
            .get("browser_download_url")
            .and_then(Value::as_str)
            .unwrap_or("");
        if dl.is_empty() {
            continue;
        }
        if name.eq_ignore_ascii_case(RELEASE_ZIP_ASSET_NAME) {
            zip_url = Some(dl.to_string());
        } else if name.eq_ignore_ascii_case(RELEASE_SHA256_ASSET_NAME) {
            sha_url = Some(dl.to_string());
        }
    }
    let zip_url = zip_url.ok_or_else(|| {
        format!("Không tìm thấy gói '{RELEASE_ZIP_ASSET_NAME}' trong bản phát hành mới nhất.")
    })?;
    let zip_bytes = winhttp_get_bytes(&zip_url, 60_000, 200 * 1024 * 1024)?;
    if let Some(s_url) = sha_url {
        let sha_raw = winhttp_get_bytes(&s_url, 15_000, 64 * 1024)?;
        let sha_txt = String::from_utf8_lossy(&sha_raw);
        let expected = sha_txt
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let actual = sha256_hex(&zip_bytes);
        if expected.len() == 64 && actual != expected {
            return Err("Kiểm tra toàn vẹn SHA-256 thất bại khi tải gói cài đặt.".to_string());
        }
    }
    Ok(zip_bytes)
}

pub fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn read_u16_le(buf: &[u8], off: usize) -> Result<u16, String> {
    let s = buf.get(off..off + 2).ok_or_else(|| "ZIP hỏng (u16)".to_string())?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

fn read_u32_le(buf: &[u8], off: usize) -> Result<u32, String> {
    let s = buf.get(off..off + 4).ok_or_else(|| "ZIP hỏng (u32)".to_string())?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

pub fn extract_zip_bytes(zip_bytes: &[u8], dest_dir: &Path) -> Result<(), String> {
    if zip_bytes.len() < 22 {
        return Err("Gói ZIP không hợp lệ.".to_string());
    }
    let min_eocd = zip_bytes.len().saturating_sub(22 + 65535);
    let mut eocd = None;
    let mut pos = zip_bytes.len() - 22;
    loop {
        if read_u32_le(zip_bytes, pos)? == 0x0605_4B50 {
            let c_len = read_u16_le(zip_bytes, pos + 20)? as usize;
            if pos + 22 + c_len == zip_bytes.len() {
                eocd = Some(pos);
                break;
            }
        }
        if pos <= min_eocd {
            break;
        }
        pos -= 1;
    }
    let eocd = eocd.ok_or_else(|| "Không tìm thấy bảng mục lục ZIP.".to_string())?;
    let total_entries = read_u16_le(zip_bytes, eocd + 10)? as usize;
    let cd_size = read_u32_le(zip_bytes, eocd + 12)? as usize;
    let cd_off = read_u32_le(zip_bytes, eocd + 16)? as usize;
    if cd_off.saturating_add(cd_size) > eocd {
        return Err("Bảng mục lục ZIP bị lỗi.".to_string());
    }

    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("Không thể tạo thư mục tạm '{}': {e}", dest_dir.display()))?;

    let mut cur = cd_off;
    let cd_end = cd_off + cd_size;
    for _ in 0..total_entries {
        if cur + 46 > cd_end || read_u32_le(zip_bytes, cur)? != 0x0201_4B50 {
            return Err("Mục lục tệp trong ZIP không hợp lệ.".to_string());
        }
        let method = read_u16_le(zip_bytes, cur + 10)?;
        let crc = read_u32_le(zip_bytes, cur + 16)?;
        let comp_sz = read_u32_le(zip_bytes, cur + 20)? as usize;
        let uncomp_sz = read_u32_le(zip_bytes, cur + 24)? as usize;
        let name_len = read_u16_le(zip_bytes, cur + 28)? as usize;
        let extra_len = read_u16_le(zip_bytes, cur + 30)? as usize;
        let comment_len = read_u16_le(zip_bytes, cur + 32)? as usize;
        let lh_off = read_u32_le(zip_bytes, cur + 42)? as usize;
        let name_end = cur + 46 + name_len;
        if name_end + extra_len + comment_len > cd_end {
            return Err("Tên tệp trong ZIP bị cắt cụt.".to_string());
        }
        let raw_name = String::from_utf8_lossy(&zip_bytes[cur + 46..name_end]).replace('\\', "/");
        cur = name_end + extra_len + comment_len;

        if raw_name.ends_with('/') || raw_name.trim_matches('/').is_empty() {
            continue;
        }
        if raw_name.starts_with('/') || raw_name.contains(':') {
            return Err(format!("Đường dẫn tệp không an toàn: {raw_name}"));
        }
        let mut rel = PathBuf::new();
        for seg in raw_name.trim_matches('/').split('/') {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg == ".." {
                return Err(format!("Phát hiện Zip-Slip: {raw_name}"));
            }
            rel.push(seg);
        }
        if rel.as_os_str().is_empty() {
            continue;
        }

        if lh_off + 30 > zip_bytes.len() || read_u32_le(zip_bytes, lh_off)? != 0x0403_4B50 {
            return Err("Header cục bộ ZIP không hợp lệ.".to_string());
        }
        let l_name = read_u16_le(zip_bytes, lh_off + 26)? as usize;
        let l_extra = read_u16_le(zip_bytes, lh_off + 28)? as usize;
        let d_start = lh_off + 30 + l_name + l_extra;
        let comp_slice = zip_bytes
            .get(d_start..d_start.saturating_add(comp_sz))
            .ok_or_else(|| "Dữ liệu nén ZIP bị thiếu.".to_string())?;

        let decoded = match method {
            0 => comp_slice.to_vec(),
            8 => {
                let mut dec = DeflateDecoder::new(comp_slice).take((uncomp_sz as u64) + 1);
                let mut out = Vec::with_capacity(uncomp_sz);
                dec.read_to_end(&mut out)
                    .map_err(|e| format!("Giải nén Deflate thất bại: {e}"))?;
                out
            }
            other => return Err(format!("Không hỗ trợ chuẩn nén ZIP #{other}.")),
        };
        if decoded.len() != uncomp_sz || crc32_ieee(&decoded) != crc {
            return Err(format!("Kiểm tra CRC-32 thất bại cho tệp '{}'.", rel.display()));
        }

        let out_path = dest_dir.join(rel);
        if let Some(p) = out_path.parent() {
            fs::create_dir_all(p)
                .map_err(|e| format!("Không thể tạo thư mục '{}': {e}", p.display()))?;
        }
        fs::write(&out_path, &decoded)
            .map_err(|e| format!("Không thể ghi tệp '{}': {e}", out_path.display()))?;
    }
    Ok(())
}

fn atomic_replace_file(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Không thể tạo thư mục '{}': {e}", parent.display()))?;
        if let Ok(entries) = fs::read_dir(parent) {
            for e in entries.flatten() {
                let n = e.file_name().to_string_lossy().to_ascii_lowercase();
                if n.contains(".exe.old") || n.contains(".dll.old") {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
    }
    let backup = PathBuf::from(format!(
        "{}.old.{}.{}",
        dst.display(),
        std::process::id(),
        now_epoch_ms()
    ));
    let mut renamed = false;
    if dst.exists() && fs::remove_file(dst).is_err() {
        fs::rename(dst, &backup)
            .map_err(|e| format!("Không thể thay thế tệp đang chạy '{}': {e}", dst.display()))?;
        renamed = true;
    }
    if let Err(e) = fs::copy(src, dst) {
        if renamed {
            let _ = fs::rename(&backup, dst);
        }
        return Err(format!("Không thể chép tệp '{}': {e}", dst.display()));
    }
    if renamed {
        let _ = fs::remove_file(&backup);
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    if !src.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dst)
        .map_err(|e| format!("Không thể tạo thư mục '{}': {e}", dst.display()))?;
    for entry in fs::read_dir(src).map_err(|e| format!("Lỗi đọc '{}': {e}", src.display()))? {
        let entry = entry.map_err(|e| format!("Lỗi duyệt thư mục: {e}"))?;
        let p = entry.path();
        let target = dst.join(entry.file_name());
        if p.is_dir() {
            copy_dir_recursive(&p, &target)?;
        } else {
            atomic_replace_file(&p, &target)?;
        }
    }
    Ok(())
}

fn add_dir_to_user_path(bin_dir: &Path) -> Result<bool, String> {
    let bin_str = bin_dir.to_string_lossy().trim_end_matches('\\').to_string();
    let subkey = to_wide_null("Environment");
    let val_name = to_wide_null("Path");

    unsafe {
        let mut hkey = HKEY::default();
        let mut disp = Default::default();
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_READ | KEY_WRITE,
            None,
            &mut hkey,
            Some(&mut disp),
        )
        .ok()
        .map_err(|e| format!("Không thể mở khóa HKCU\\Environment: {e}"))?;

        let mut val_type = REG_VALUE_TYPE::default();
        let mut byte_len: u32 = 0;
        let query_status = RegQueryValueExW(
            hkey,
            PCWSTR(val_name.as_ptr()),
            None,
            Some(&mut val_type),
            None,
            Some(&mut byte_len),
        );

        let existing = if query_status.is_ok() && byte_len >= 2 {
            let mut buf = vec![0u16; (byte_len as usize).div_ceil(2) + 1];
            let _ = RegQueryValueExW(
                hkey,
                PCWSTR(val_name.as_ptr()),
                None,
                Some(&mut val_type),
                Some(buf.as_mut_ptr().cast::<u8>()),
                Some(&mut byte_len),
            );
            let u16_len = (byte_len as usize) / 2;
            let slice = &buf[..u16_len];
            let trimmed_len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            String::from_utf16_lossy(&slice[..trimmed_len])
        } else {
            val_type = REG_EXPAND_SZ;
            String::new()
        };

        let already_present = existing
            .split(';')
            .map(|s| s.trim().trim_end_matches('\\'))
            .any(|s| s.eq_ignore_ascii_case(&bin_str));

        if already_present {
            let _ = RegCloseKey(hkey);
            return Ok(false);
        }

        let updated = if existing.trim().is_empty() {
            bin_str
        } else if existing.ends_with(';') {
            format!("{existing}{bin_str}")
        } else {
            format!("{existing};{bin_str}")
        };

        let wide = to_wide_null(&updated);
        let raw_bytes =
            std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), wide.len() * size_of::<u16>());
        let write_type = if val_type == REG_SZ || val_type == REG_EXPAND_SZ {
            val_type
        } else {
            REG_EXPAND_SZ
        };
        let set_res = RegSetValueExW(
            hkey,
            PCWSTR(val_name.as_ptr()),
            0,
            write_type,
            Some(raw_bytes),
        );
        let _ = RegCloseKey(hkey);
        set_res
            .ok()
            .map_err(|e| format!("Không thể cập nhật biến PATH: {e}"))?;

        let env_param = to_wide_null("Environment");
        let mut _result: usize = 0;
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            WPARAM(0),
            LPARAM(env_param.as_ptr() as isize),
            SMTO_ABORTIFHUNG,
            1500,
            Some(&mut _result),
        );
        Ok(true)
    }
}

fn copy_text_to_clipboard(hwnd: HWND, text: &str) -> bool {
    let wide = to_wide_null(text);
    let byte_len = wide.len() * size_of::<u16>();
    unsafe {
        if OpenClipboard(hwnd).is_err() {
            return false;
        }
        let _ = EmptyClipboard();
        let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, byte_len) else {
            let _ = CloseClipboard();
            return false;
        };
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            let _ = CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr().cast::<u8>(), ptr.cast::<u8>(), byte_len);
        let _ = GlobalUnlock(hmem);
        let ok = SetClipboardData(CF_UNICODETEXT_VAL, windows::Win32::Foundation::HANDLE(hmem.0))
            .is_ok();
        let _ = CloseClipboard();
        ok
    }
}

#[derive(Debug, Clone)]
struct InstallJobConfig {
    install_dir: PathBuf,
    auto_update: bool,
    add_to_path: bool,
    sync_plugin: bool,
    setup_extension: bool,
    api_url: String,
}

#[derive(Debug, Clone)]
struct InstallOutcome {
    installed_version: String,
    install_dir: PathBuf,
    extension_profiles: Vec<String>,
    used_embedded_payload: bool,
}

fn perform_installation<F>(cfg: &InstallJobConfig, mut report: F) -> Result<InstallOutcome, String>
where
    F: FnMut(i32, &str),
{
    report(12, "Đang kiểm tra gói cài đặt nhúng và chữ ký toàn vẹn SHA-256...");
    let current_exe =
        env::current_exe().map_err(|e| format!("Không thể xác định tệp thực thi: {e}"))?;
    let (zip_bytes, used_embedded) = match read_embedded_payload_from_file(&current_exe)? {
        Some(bytes) => (bytes, true),
        None => {
            report(22, "Đang tải gói nhị phân mới nhất từ GitHub Releases (WinHTTP TLS)...");
            (download_latest_release_zip(&cfg.api_url)?, false)
        }
    };

    report(42, "Đang giải nén tệp nhị phân Pure-Rust (agy-computer-use.exe) & Extension...");
    fs::create_dir_all(&cfg.install_dir)
        .map_err(|e| format!("Không thể tạo thư mục '{}': {e}", cfg.install_dir.display()))?;
    let stage = cfg
        .install_dir
        .join(format!(".setup-stage-{}-{}", std::process::id(), now_epoch_ms()));

    let res = (|| -> Result<InstallOutcome, String> {
        extract_zip_bytes(&zip_bytes, &stage)?;

        let staged_exe = stage.join("bin").join("agy-computer-use.exe");
        if !staged_exe.is_file() {
            return Err("Gói cài đặt thiếu tệp bin\\agy-computer-use.exe.".to_string());
        }

        let dest_bin = cfg.install_dir.join("bin");
        let dest_exe = dest_bin.join("agy-computer-use.exe");
        atomic_replace_file(&staged_exe, &dest_exe)?;

        let staged_dll = stage.join("bin").join("agy_desktop.dll");
        if staged_dll.is_file() {
            let _ = atomic_replace_file(&staged_dll, &dest_bin.join("agy_desktop.dll"));
        }

        for folder in ["extension", ".agent", "ffi"] {
            let s = stage.join(folder);
            if s.is_dir() {
                copy_dir_recursive(&s, &cfg.install_dir.join(folder))?;
            }
        }
        for file_name in [
            "install.ps1",
            "caidatnhanh.bat",
            "capnhat.bat",
            "cai-extension-chrome.bat",
            "README.md",
        ] {
            let sf = stage.join(file_name);
            if sf.is_file() {
                let _ = atomic_replace_file(&sf, &cfg.install_dir.join(file_name));
            }
        }

        // Persist user's silent background auto-update preference
        let settings_path = cfg.install_dir.join("settings.json");
        let settings_json = serde_json::to_string_pretty(&json!({
            "auto_update": cfg.auto_update
        }))
        .unwrap_or_default();
        let _ = fs::write(settings_path, format!("{settings_json}\n"));

        if cfg.sync_plugin {
            report(72, "Đang đăng ký Plugin, Rules, Skill & MCP Server vào Google Antigravity...");
            let status = Command::new(&dest_exe)
                .arg("--sync-plugin")
                .arg("--install-dir")
                .arg(&cfg.install_dir)
                .status()
                .map_err(|e| format!("Không thể chạy --sync-plugin: {e}"))?;
            if !status.success() {
                return Err("Đăng ký Plugin Antigravity thất bại.".to_string());
            }
        }

        let mut extension_profiles = Vec::new();
        if cfg.setup_extension {
            report(86, "Đang kích hoạt cầu nối Chrome Native Messaging & Extension Hub...");
            if let Ok(out) = Command::new(&dest_exe).arg("--setup-extension").output() {
                if let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) {
                    if let Some(arr) = v.get("installed_profiles").and_then(Value::as_array) {
                        for item in arr {
                            if let Some(p) = item.as_str() {
                                extension_profiles.push(p.to_string());
                            }
                        }
                    }
                }
            }
        }

        if cfg.add_to_path {
            report(94, "Đang cập nhật biến môi trường PATH người dùng...");
            let _ = add_dir_to_user_path(&dest_bin);
        }

        let installed_version =
            detect_existing_version(&cfg.install_dir).unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
        report(
            100,
            &format!(
                "Hoàn tất cài đặt v{installed_version}! Bấm 'Refresh MCP servers' trong Antigravity để dùng ngay."
            ),
        );

        Ok(InstallOutcome {
            installed_version,
            install_dir: cfg.install_dir.clone(),
            extension_profiles,
            used_embedded_payload: used_embedded,
        })
    })();

    let _ = fs::remove_dir_all(&stage);
    res
}

// --- Native Win32 GUI State ---

struct GuiState {
    install_dir: PathBuf,
    existing_version: Option<String>,
    progress: i32,
    installing: bool,
    completed: bool,
    failed: bool,
    status_line: String,
    extension_ready_profiles: Vec<String>,
    chk_auto_update: isize,
    chk_add_path: isize,
    btn_install: isize,
    btn_extension: isize,
    font_title: isize,
    font_sub: isize,
    font_body: isize,
    font_bold: isize,
    brush_bg: isize,
}

static GUI_STATE: OnceLock<Mutex<GuiState>> = OnceLock::new();

fn gui_state() -> &'static Mutex<GuiState> {
    GUI_STATE.get().expect("GUI state initialized")
}

fn scale_px(px: i32, dpi: u32) -> i32 {
    ((px as i64 * dpi as i64 + 48) / 96) as i32
}

fn make_font(height_logical: i32, weight: i32, dpi: u32) -> HFONT {
    let face = to_wide_null("Segoe UI");
    let px_h = -scale_px(height_logical, dpi);
    unsafe {
        CreateFontW(
            px_h,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_TT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            PCWSTR(face.as_ptr()),
        )
    }
}

fn show_extension_instructions(hwnd: HWND, install_dir: &Path, profiles: &[String]) {
    let ext_dir = install_dir.join("extension");
    let ext_str = ext_dir.to_string_lossy().to_string();
    let _ = copy_text_to_clipboard(hwnd, &ext_str);
    let msg = if !profiles.is_empty() {
        format!(
            "AGY Chrome Extension đã được cài sẵn trên: {}.\n\nNếu muốn cài thêm cho một tài khoản Chrome khác, đường dẫn thư mục Extension đã được chép sẵn vào Clipboard:\n{}\n\n1. Mở chrome://extensions trên Chrome\n2. Bật Developer mode (góc phải trên)\n3. Bấm Load unpacked -> Nhấn Ctrl+V -> Enter -> Select Folder.",
            profiles.join(", "),
            ext_str
        )
    } else {
        format!(
            "Đã chép sẵn đường dẫn thư mục Chrome Extension vào Clipboard:\n{}\n\nLàm 1 lần duy nhất (từ sau tự động cập nhật, không hỏi quyền lại):\n1. Mở tab mới trên Chrome và gõ:  chrome://extensions\n2. Bật công tắc 'Developer mode' ở góc phải trên\n3. Bấm 'Load unpacked' -> Nhấn Ctrl+V -> Enter -> Select Folder.",
            ext_str
        )
    };
    let title_w = to_wide_null("Hướng dẫn gắn AGY Chrome Extension (1 lần duy nhất)");
    let msg_w = to_wide_null(&msg);
    unsafe {
        let _ = MessageBoxW(
            hwnd,
            PCWSTR(msg_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CREATE => {
            let dpi = GetDpiForWindow(hwnd).max(96);
            let f_title = make_font(20, FW_BOLD.0 as i32, dpi);
            let f_sub = make_font(13, FW_NORMAL.0 as i32, dpi);
            let f_body = make_font(14, FW_NORMAL.0 as i32, dpi);
            let f_bold = make_font(14, FW_SEMIBOLD.0 as i32, dpi);
            let brush_bg = CreateSolidBrush(rgb(248, 250, 252));

            let hinst = GetModuleHandleW(PCWSTR::null()).unwrap_or_default();
            let btn_class = to_wide_null("BUTTON");

            let chk1_txt = to_wide_null(
                "Tự động cập nhật ngầm khi có phiên bản mới (giống Chrome / VS Code)",
            );
            let chk2_txt =
                to_wide_null("Thêm lệnh agy-computer-use vào biến môi trường PATH người dùng");

            let is_upgrade = gui_state()
                .lock()
                .map(|s| s.existing_version.is_some())
                .unwrap_or(false);
            let primary_txt = to_wide_null(if is_upgrade {
                "Cập nhật ngay"
            } else {
                "Cài đặt ngay"
            });
            let ext_txt = to_wide_null("Hướng dẫn Chrome Extension");

            let chk1 = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(btn_class.as_ptr()),
                PCWSTR(chk1_txt.as_ptr()),
                WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_AUTOCHECKBOX as u32),
                scale_px(28, dpi),
                scale_px(178, dpi),
                scale_px(520, dpi),
                scale_px(26, dpi),
                hwnd,
                HMENU(ID_CHK_AUTO_UPDATE as *mut c_void),
                HINSTANCE(hinst.0),
                None,
            )
            .unwrap_or_default();

            let chk2 = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(btn_class.as_ptr()),
                PCWSTR(chk2_txt.as_ptr()),
                WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_AUTOCHECKBOX as u32),
                scale_px(28, dpi),
                scale_px(210, dpi),
                scale_px(520, dpi),
                scale_px(26, dpi),
                hwnd,
                HMENU(ID_CHK_ADD_PATH as *mut c_void),
                HINSTANCE(hinst.0),
                None,
            )
            .unwrap_or_default();

            let btn_ext = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(btn_class.as_ptr()),
                PCWSTR(ext_txt.as_ptr()),
                WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_PUSHBUTTON as u32),
                scale_px(28, dpi),
                scale_px(326, dpi),
                scale_px(230, dpi),
                scale_px(38, dpi),
                hwnd,
                HMENU(ID_BTN_EXTENSION as *mut c_void),
                HINSTANCE(hinst.0),
                None,
            )
            .unwrap_or_default();

            let btn_inst = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(btn_class.as_ptr()),
                PCWSTR(primary_txt.as_ptr()),
                WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_DEFPUSHBUTTON as u32),
                scale_px(372, dpi),
                scale_px(326, dpi),
                scale_px(180, dpi),
                scale_px(38, dpi),
                hwnd,
                HMENU(ID_BTN_INSTALL as *mut c_void),
                HINSTANCE(hinst.0),
                None,
            )
            .unwrap_or_default();

            for ctrl in [chk1, chk2, btn_ext] {
                let _ = SendMessageW(ctrl, WM_SETFONT, WPARAM(f_body.0 as usize), LPARAM(1));
            }
            let _ = SendMessageW(btn_inst, WM_SETFONT, WPARAM(f_bold.0 as usize), LPARAM(1));
            let _ = SendMessageW(chk1, BM_SETCHECK_MSG, WPARAM(BST_CHECKED_VAL), LPARAM(0));
            let _ = SendMessageW(chk2, BM_SETCHECK_MSG, WPARAM(BST_CHECKED_VAL), LPARAM(0));

            if let Ok(mut st) = gui_state().lock() {
                st.chk_auto_update = chk1.0 as isize;
                st.chk_add_path = chk2.0 as isize;
                st.btn_install = btn_inst.0 as isize;
                st.btn_extension = btn_ext.0 as isize;
                st.font_title = f_title.0 as isize;
                st.font_sub = f_sub.0 as isize;
                st.font_body = f_body.0 as isize;
                st.font_bold = f_bold.0 as isize;
                st.brush_bg = brush_bg.0 as isize;
            }
            LRESULT(0)
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let hdc = HDC(wparam.0 as *mut c_void);
            let _ = SetBkMode(hdc, TRANSPARENT);
            let _ = SetTextColor(hdc, rgb(15, 23, 42));
            let brush = gui_state()
                .lock()
                .map(|s| HBRUSH(s.brush_bg as *mut c_void))
                .unwrap_or_default();
            LRESULT(brush.0 as isize)
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            if id == ID_BTN_EXTENSION {
                let (dir, profiles) = gui_state()
                    .lock()
                    .map(|s| (s.install_dir.clone(), s.extension_ready_profiles.clone()))
                    .unwrap_or_else(|_| (default_install_dir(), Vec::new()));
                show_extension_instructions(hwnd, &dir, &profiles);
                return LRESULT(0);
            }
            if id == ID_BTN_INSTALL {
                let mut should_close = false;
                let mut job_cfg = None;
                if let Ok(mut st) = gui_state().lock() {
                    if st.installing {
                        return LRESULT(0);
                    }
                    if st.completed {
                        should_close = true;
                    } else {
                        let chk1 = HWND(st.chk_auto_update as *mut c_void);
                        let chk2 = HWND(st.chk_add_path as *mut c_void);
                        let auto_upd =
                            SendMessageW(chk1, BM_GETCHECK_MSG, WPARAM(0), LPARAM(0)).0
                                == BST_CHECKED_VAL as isize;
                        let add_path =
                            SendMessageW(chk2, BM_GETCHECK_MSG, WPARAM(0), LPARAM(0)).0
                                == BST_CHECKED_VAL as isize;
                        st.installing = true;
                        st.failed = false;
                        st.progress = 6;
                        st.status_line = "Đang khởi tạo tiến trình cài đặt...".to_string();
                        let btn = HWND(st.btn_install as *mut c_void);
                        let _ = EnableWindow(btn, false);
                        let _ = EnableWindow(chk1, false);
                        let _ = EnableWindow(chk2, false);
                        let wait_txt = to_wide_null("Đang xử lý...");
                        let _ = SetWindowTextW(btn, PCWSTR(wait_txt.as_ptr()));
                        job_cfg = Some(InstallJobConfig {
                            install_dir: st.install_dir.clone(),
                            auto_update: auto_upd,
                            add_to_path: add_path,
                            sync_plugin: true,
                            setup_extension: true,
                            api_url: DEFAULT_RELEASE_API_URL.to_string(),
                        });
                    }
                }
                if should_close {
                    let _ = DestroyWindow(hwnd);
                    return LRESULT(0);
                }
                let _ = InvalidateRect(hwnd, None, true);
                if let Some(cfg) = job_cfg {
                    let hwnd_raw = hwnd.0 as isize;
                    std::thread::spawn(move || {
                        let target_hwnd = HWND(hwnd_raw as *mut c_void);
                        let outcome = perform_installation(&cfg, |pct, text| {
                            if let Ok(mut st) = gui_state().lock() {
                                st.progress = pct.clamp(0, 100);
                                st.status_line = text.to_string();
                            }
                            unsafe {
                                let _ = PostMessageW(
                                    target_hwnd,
                                    WM_INSTALL_PROGRESS,
                                    WPARAM(pct as usize),
                                    LPARAM(0),
                                );
                            }
                        });

                        let mut err_popup = None;
                        if let Ok(mut st) = gui_state().lock() {
                            st.installing = false;
                            match outcome {
                                Ok(ok) => {
                                    st.completed = true;
                                    st.failed = false;
                                    st.progress = 100;
                                    st.existing_version = Some(ok.installed_version.clone());
                                    st.extension_ready_profiles = ok.extension_profiles.clone();
                                    if ok.extension_profiles.is_empty() {
                                        let ext_path =
                                            ok.install_dir.join("extension").to_string_lossy().to_string();
                                        let _ = copy_text_to_clipboard(target_hwnd, &ext_path);
                                        st.status_line = format!(
                                            "Hoàn tất v{}! Đã chép đường dẫn Chrome Extension vào Clipboard — bấm nút bên trái nếu chưa gắn Extension.",
                                            ok.installed_version
                                        );
                                    } else {
                                        st.status_line = format!(
                                            "Hoàn tất v{}! Chrome Extension đã sẵn sàng ({}). Mở Antigravity và bấm 'Refresh MCP servers'.",
                                            ok.installed_version,
                                            ok.extension_profiles.join(", ")
                                        );
                                    }
                                }
                                Err(e) => {
                                    st.failed = true;
                                    st.status_line = format!("Lỗi: {e}");
                                    err_popup = Some(e);
                                }
                            }
                        }
                        unsafe {
                            let _ = PostMessageW(
                                target_hwnd,
                                WM_INSTALL_FINISHED,
                                WPARAM(usize::from(err_popup.is_none())),
                                LPARAM(0),
                            );
                        }
                        if let Some(err_msg) = err_popup {
                            let t_w = to_wide_null("Lỗi cài đặt AGY Computer Use");
                            let m_w = to_wide_null(&err_msg);
                            unsafe {
                                let _ = MessageBoxW(
                                    target_hwnd,
                                    PCWSTR(m_w.as_ptr()),
                                    PCWSTR(t_w.as_ptr()),
                                    MB_OK | MB_ICONERROR,
                                );
                            }
                        }
                    });
                }
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_INSTALL_PROGRESS => {
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_INSTALL_FINISHED => {
            if let Ok(st) = gui_state().lock() {
                let btn = HWND(st.btn_install as *mut c_void);
                let _ = EnableWindow(btn, true);
                if st.completed {
                    let done_txt = to_wide_null("Hoàn tất (Đóng)");
                    let _ = SetWindowTextW(btn, PCWSTR(done_txt.as_ptr()));
                } else {
                    let chk1 = HWND(st.chk_auto_update as *mut c_void);
                    let chk2 = HWND(st.chk_add_path as *mut c_void);
                    let _ = EnableWindow(chk1, true);
                    let _ = EnableWindow(chk2, true);
                    let retry_txt = to_wide_null("Thử lại");
                    let _ = SetWindowTextW(btn, PCWSTR(retry_txt.as_ptr()));
                }
            }
            let _ = InvalidateRect(hwnd, None, true);
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let dpi = GetDpiForWindow(hwnd).max(96);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);

            let (
                install_dir_str,
                existing_ver,
                progress,
                completed,
                failed,
                status_line,
                f_title,
                f_sub,
                f_body,
                f_bold,
                bg_brush,
            ) = {
                let st = gui_state().lock().unwrap_or_else(|e| e.into_inner());
                (
                    st.install_dir.to_string_lossy().to_string(),
                    st.existing_version.clone(),
                    st.progress,
                    st.completed,
                    st.failed,
                    st.status_line.clone(),
                    HFONT(st.font_title as *mut c_void),
                    HFONT(st.font_sub as *mut c_void),
                    HFONT(st.font_body as *mut c_void),
                    HFONT(st.font_bold as *mut c_void),
                    HBRUSH(st.brush_bg as *mut c_void),
                )
            };

            // 1. Background surface
            let _ = FillRect(hdc, &rc, bg_brush);

            // 2. Top dark-slate brand banner + #31A8FF accent bar
            let header_h = scale_px(84, dpi);
            let header_rc = RECT {
                left: 0,
                top: 0,
                right: rc.right,
                bottom: header_h,
            };
            let header_brush = CreateSolidBrush(rgb(15, 23, 42));
            let _ = FillRect(hdc, &header_rc, header_brush);
            let _ = DeleteObject(HGDIOBJ(header_brush.0));

            let accent_rc = RECT {
                left: 0,
                top: header_h - scale_px(3, dpi),
                right: rc.right,
                bottom: header_h,
            };
            let accent_brush = CreateSolidBrush(rgb(49, 168, 255));
            let _ = FillRect(hdc, &accent_rc, accent_brush);
            let _ = DeleteObject(HGDIOBJ(accent_brush.0));

            let _ = SetBkMode(hdc, TRANSPARENT);
            let prev_font = SelectObject(hdc, HGDIOBJ(f_title.0));
            let _ = SetTextColor(hdc, rgb(255, 255, 255));
            let mut title_w =
                to_wide_buf(&format!("AGY Computer Use v{} (Pure Rust)", env!("CARGO_PKG_VERSION")));
            let mut title_rc = RECT {
                left: scale_px(28, dpi),
                top: scale_px(16, dpi),
                right: rc.right - scale_px(24, dpi),
                bottom: scale_px(48, dpi),
            };
            let _ = DrawTextW(
                hdc,
                &mut title_w,
                &mut title_rc,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );

            let _ = SelectObject(hdc, HGDIOBJ(f_sub.0));
            let _ = SetTextColor(hdc, rgb(148, 197, 255));
            let mut sub_w = to_wide_buf(
                "Bộ cài đặt & cập nhật 1-click cho Google Antigravity trên Windows x64",
            );
            let mut sub_rc = RECT {
                left: scale_px(28, dpi),
                top: scale_px(48, dpi),
                right: rc.right - scale_px(24, dpi),
                bottom: scale_px(74, dpi),
            };
            let _ = DrawTextW(
                hdc,
                &mut sub_w,
                &mut sub_rc,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );

            // 3. Info card (current version + target folder)
            let card_rc = RECT {
                left: scale_px(28, dpi),
                top: scale_px(98, dpi),
                right: rc.right - scale_px(28, dpi),
                bottom: scale_px(164, dpi),
            };
            let card_border = CreateSolidBrush(rgb(203, 213, 225));
            let _ = FillRect(hdc, &card_rc, card_border);
            let _ = DeleteObject(HGDIOBJ(card_border.0));

            let card_inner = RECT {
                left: card_rc.left + 1,
                top: card_rc.top + 1,
                right: card_rc.right - 1,
                bottom: card_rc.bottom - 1,
            };
            let white_brush = CreateSolidBrush(rgb(255, 255, 255));
            let _ = FillRect(hdc, &card_inner, white_brush);
            let _ = DeleteObject(HGDIOBJ(white_brush.0));

            let _ = SelectObject(hdc, HGDIOBJ(f_bold.0));
            let _ = SetTextColor(hdc, rgb(15, 23, 42));
            let ver_status = match existing_ver {
                Some(v) => format!(
                    "Trạng thái: Đang cài bản v{v}  →  Nâng cấp giữ nguyên cấu hình lên v{}",
                    env!("CARGO_PKG_VERSION")
                ),
                None => format!(
                    "Trạng thái: Cài đặt mới phiên bản v{} (không cần Rust / Node.js / .NET)",
                    env!("CARGO_PKG_VERSION")
                ),
            };
            let mut ver_w = to_wide_buf(&ver_status);
            let mut ver_rc = RECT {
                left: card_inner.left + scale_px(14, dpi),
                top: card_inner.top + scale_px(10, dpi),
                right: card_inner.right - scale_px(14, dpi),
                bottom: card_inner.top + scale_px(34, dpi),
            };
            let _ = DrawTextW(
                hdc,
                &mut ver_w,
                &mut ver_rc,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );

            let _ = SelectObject(hdc, HGDIOBJ(f_sub.0));
            let _ = SetTextColor(hdc, rgb(71, 85, 105));
            let mut path_w = to_wide_buf(&format!("Thư mục cài đặt: {install_dir_str}"));
            let mut path_rc = RECT {
                left: card_inner.left + scale_px(14, dpi),
                top: card_inner.top + scale_px(34, dpi),
                right: card_inner.right - scale_px(14, dpi),
                bottom: card_inner.bottom - scale_px(8, dpi),
            };
            let _ = DrawTextW(
                hdc,
                &mut path_w,
                &mut path_rc,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );

            // 4. Custom smooth #31A8FF / #16A34A progress bar
            let bar_track = RECT {
                left: scale_px(28, dpi),
                top: scale_px(252, dpi),
                right: rc.right - scale_px(28, dpi),
                bottom: scale_px(268, dpi),
            };
            let track_brush = CreateSolidBrush(rgb(226, 232, 240));
            let _ = FillRect(hdc, &bar_track, track_brush);
            let _ = DeleteObject(HGDIOBJ(track_brush.0));

            if progress > 0 {
                let total_w = (bar_track.right - bar_track.left).max(1);
                let fill_w = ((total_w as i64 * progress.clamp(0, 100) as i64) / 100) as i32;
                let bar_fill = RECT {
                    left: bar_track.left,
                    top: bar_track.top,
                    right: (bar_track.left + fill_w).min(bar_track.right),
                    bottom: bar_track.bottom,
                };
                let fill_color = if failed {
                    rgb(220, 38, 38)
                } else if completed {
                    rgb(22, 163, 74)
                } else {
                    rgb(49, 168, 255)
                };
                let fill_brush = CreateSolidBrush(fill_color);
                let _ = FillRect(hdc, &bar_fill, fill_brush);
                let _ = DeleteObject(HGDIOBJ(fill_brush.0));
            }

            // 5. Status message line
            let _ = SelectObject(hdc, HGDIOBJ(f_body.0));
            let status_color = if failed {
                rgb(185, 28, 28)
            } else if completed {
                rgb(21, 128, 61)
            } else {
                rgb(51, 65, 85)
            };
            let _ = SetTextColor(hdc, status_color);
            let mut st_w = to_wide_buf(&status_line);
            let mut st_rc = RECT {
                left: scale_px(28, dpi),
                top: scale_px(276, dpi),
                right: rc.right - scale_px(28, dpi),
                bottom: scale_px(318, dpi),
            };
            let _ = DrawTextW(
                hdc,
                &mut st_w,
                &mut st_rc,
                DT_LEFT | DT_WORDBREAK | DT_NOPREFIX,
            );

            let _ = SelectObject(hdc, prev_font);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_DESTROY => {
            if let Ok(st) = gui_state().lock() {
                for obj in [
                    st.font_title,
                    st.font_sub,
                    st.font_body,
                    st.font_bold,
                    st.brush_bg,
                ] {
                    if obj != 0 {
                        let _ = DeleteObject(HGDIOBJ(obj as *mut c_void));
                    }
                }
            }
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn run_gui_installer(install_dir: PathBuf) -> i32 {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let existing = detect_existing_version(&install_dir);
    let initial_status = match &existing {
        Some(v) => format!(
            "Bấm 'Cập nhật ngay' để nâng cấp từ v{v} lên v{} (không cần cài lại Chrome Extension).",
            env!("CARGO_PKG_VERSION")
        ),
        None => "Bấm 'Cài đặt ngay' để tự động cài Plugin, MCP Server và Chrome Extension Bridge."
            .to_string(),
    };

    let _ = GUI_STATE.set(Mutex::new(GuiState {
        install_dir,
        existing_version: existing,
        progress: 0,
        installing: false,
        completed: false,
        failed: false,
        status_line: initial_status,
        extension_ready_profiles: Vec::new(),
        chk_auto_update: 0,
        chk_add_path: 0,
        btn_install: 0,
        btn_extension: 0,
        font_title: 0,
        font_sub: 0,
        font_body: 0,
        font_bold: 0,
        brush_bg: 0,
    }));

    unsafe {
        let hinst = GetModuleHandleW(PCWSTR::null()).unwrap_or_default();
        let class_name = w!("AGYComputerUseSetupWnd");
        let cursor = LoadCursorW(HINSTANCE::default(), IDC_ARROW).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wnd_proc),
            hInstance: HINSTANCE(hinst.0),
            hCursor: cursor,
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);

        let dpi = GetDpiForSystem().max(96);
        let win_w = scale_px(596, dpi);
        let win_h = scale_px(420, dpi);
        let screen_w = GetSystemMetrics(SM_CXSCREEN);
        let screen_h = GetSystemMetrics(SM_CYSCREEN);
        let pos_x = ((screen_w - win_w) / 2).max(20);
        let pos_y = ((screen_h - win_h) / 2).max(20);

        let title = to_wide_null(&format!(
            "Cài đặt AGY Computer Use v{} (Pure Rust)",
            env!("CARGO_PKG_VERSION")
        ));
        let style = WINDOW_STYLE(
            WS_OVERLAPPED.0 | WS_CAPTION.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0 | WS_VISIBLE.0,
        );
        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            PCWSTR(title.as_ptr()),
            style,
            pos_x,
            pos_y,
            win_w,
            win_h,
            HWND::default(),
            HMENU::default(),
            HINSTANCE(hinst.0),
            None,
        ) else {
            return 1;
        };

        let _ = ShowWindow(hwnd, SW_SHOW);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).into() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    0
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| matches!(a.as_str(), "--version" | "-V")) {
        println!("AGY-Computer-Use-Setup {}", env!("CARGO_PKG_VERSION"));
        std::process::exit(0);
    }

    let install_dir = args
        .windows(2)
        .find(|w| w[0] == "--install-dir")
        .map(|w| PathBuf::from(&w[1]))
        .unwrap_or_else(default_install_dir);

    let is_silent = args
        .iter()
        .any(|a| matches!(a.as_str(), "--silent" | "/S" | "/s" | "--quiet"));

    if is_silent {
        let no_path = args.iter().any(|a| a == "--no-path");
        let no_plugin = args.iter().any(|a| a == "--no-plugin");
        let no_ext = args.iter().any(|a| a == "--no-extension-setup");
        let auto_update = !args.iter().any(|a| a == "--no-auto-update");
        let api_url = args
            .windows(2)
            .find(|w| w[0] == "--api-url")
            .map(|w| w[1].clone())
            .unwrap_or_else(|| DEFAULT_RELEASE_API_URL.to_string());

        let cfg = InstallJobConfig {
            install_dir,
            auto_update,
            add_to_path: !no_path,
            sync_plugin: !no_plugin,
            setup_extension: !no_ext,
            api_url,
        };
        match perform_installation(&cfg, |_, _| {}) {
            Ok(ok) => {
                println!(
                    "{}",
                    serde_json::to_string(&json!({
                        "ok": true,
                        "installed_version": ok.installed_version,
                        "install_dir": ok.install_dir.to_string_lossy(),
                        "used_embedded_payload": ok.used_embedded_payload,
                        "extension_profiles": ok.extension_profiles,
                    }))
                    .unwrap_or_default()
                );
                std::process::exit(0);
            }
            Err(err) => {
                eprintln!(
                    "{}",
                    serde_json::to_string(&json!({
                        "ok": false,
                        "error": err,
                    }))
                    .unwrap_or_default()
                );
                std::process::exit(1);
            }
        }
    }

    std::process::exit(run_gui_installer(install_dir));
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::DeflateEncoder;
    use flate2::Compression;
    use std::io::Write;

    #[test]
    fn embedded_payload_trailer_verifies_sha256_and_detects_tampering() {
        let tmp = env::temp_dir().join(format!("agy-setup-test-{}.exe", now_epoch_ms()));
        let mut fake_exe = b"MZ-STUB-INSTALLER-HEADER".to_vec();

        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(b"HELLO-AGY-PAYLOAD").unwrap();
        let comp = enc.finish().unwrap();
        let crc = crc32_ieee(b"HELLO-AGY-PAYLOAD");

        // Build 1-file PKZIP archive (`bin/hello.txt`)
        let name = b"bin/hello.txt";
        let mut zip = Vec::new();
        zip.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&8u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(17u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(name);
        zip.extend_from_slice(&comp);

        let cd_off = zip.len() as u32;
        zip.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&8u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(17u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(name);
        let cd_sz = (zip.len() as u32) - cd_off;

        zip.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&cd_sz.to_le_bytes());
        zip.extend_from_slice(&cd_off.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());

        let sha = sha256_bytes(&zip);
        fake_exe.extend_from_slice(&zip);
        fake_exe.extend_from_slice(&(zip.len() as u64).to_le_bytes());
        fake_exe.extend_from_slice(&sha);
        fake_exe.extend_from_slice(TRAILER_MAGIC);
        fs::write(&tmp, &fake_exe).unwrap();

        let extracted_payload = read_embedded_payload_from_file(&tmp).unwrap().unwrap();
        let out_dir = env::temp_dir().join(format!("agy-setup-unz-{}", now_epoch_ms()));
        extract_zip_bytes(&extracted_payload, &out_dir).unwrap();
        assert_eq!(
            fs::read(out_dir.join("bin").join("hello.txt")).unwrap(),
            b"HELLO-AGY-PAYLOAD"
        );

        // Tamper 1 byte in embedded payload -> SHA-256 must fail closed!
        fake_exe[30] ^= 0xFF;
        fs::write(&tmp, &fake_exe).unwrap();
        assert!(read_embedded_payload_from_file(&tmp).is_err());

        let _ = fs::remove_file(&tmp);
        let _ = fs::remove_dir_all(&out_dir);
    }
}
